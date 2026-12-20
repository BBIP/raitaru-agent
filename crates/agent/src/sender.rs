//! 서버 전송. `reqwest::Client` 하나로 연결을 재사용하고, 실패하면 버퍼에 두고 백오프 후 오래된 것부터 다시 보낸다.

use std::time::Duration;

use raitaru_protocol::{Telemetry, TelemetryAck};
use reqwest::StatusCode;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::backoff::{Backoff, rand_u64};
use crate::buffer::Buffer;
use crate::config::Config;

/// 서버가 준 간격을 이 범위로 자른다. 5초 배수, 한 창 최대 120샘플(protocol Limits).
pub fn clamp_interval(sec: u32) -> u32 {
    (sec.clamp(10, 600) / 5) * 5
}

/// `reqwest::Client` 생성 오류를 사용자용 메시지로 바꾼다(전송·등록 공통).
/// rustls-platform-verifier는 시스템 CA 인증서가 하나도 없으면 여기서 실패한다(최소 이미지 등).
pub(crate) fn client_build_error(e: reqwest::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "HTTP 클라이언트 생성 실패: {}. 시스템 CA 인증서(ca-certificates 패키지)가 설치돼 있는지 확인",
        error_chain(&e)
    )
}

/// 오류와 그 원인들을 `: `로 이어 한 줄로 만든다.
pub(crate) fn error_chain(e: &dyn std::error::Error) -> String {
    std::iter::successors(Some(e), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// 전송·등록 공통 HTTP 클라이언트 설정(User-Agent, 요청·연결 제한 시간).
pub(crate) fn client_builder(timeout: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("raitaru-agent/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
}

#[derive(Debug)]
enum Outcome {
    /// 받음. 응답 본문을 해석하지 못하면 `None`.
    Sent(Option<TelemetryAck>),
    /// 다시 보내면 안 됨(형식 오류 등). 버린다.
    Reject(String),
    /// 나중에 다시 보냄(네트워크, 5xx, 429, 인증).
    Retry(String),
}

pub struct Sender {
    client: reqwest::Client,
    url: String,
    cfg: Config,
    /// 지표 응답의 `heartbeat_sec`을 생존 신호 작업에 알린다. 없으면 알리지 않는다.
    heartbeat_tx: Option<watch::Sender<u32>>,
}

impl Sender {
    pub fn new(cfg: Config) -> anyhow::Result<Self> {
        let client = client_builder(cfg.request_timeout)
            .pool_idle_timeout(Duration::from_secs(900))
            .pool_max_idle_per_host(1)
            .build()
            .map_err(client_build_error)?;
        Ok(Self {
            client,
            url: cfg.telemetry_url(),
            cfg,
            heartbeat_tx: None,
        })
    }

    /// 지표 응답마다 `heartbeat_sec`을 `tx`로 보낸다(생존 신호 작업이 받음).
    pub fn with_heartbeat(mut self, tx: watch::Sender<u32>) -> Self {
        self.heartbeat_tx = Some(tx);
        self
    }

    async fn send(&self, body: &str) -> Outcome {
        let mut req = self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_owned());
        if let Some(t) = self.cfg.bearer_token() {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return Outcome::Retry(format!("요청 실패: {e}")),
        };
        let status = resp.status();
        if status.is_success() {
            return Outcome::Sent(resp.json::<TelemetryAck>().await.ok());
        }
        match status {
            StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::UNPROCESSABLE_ENTITY
            | StatusCode::CONFLICT => Outcome::Reject(format!("서버가 거부: {status}")),
            // 401·403은 credential 문제. 데이터는 지키고 계속 재시도한다.
            _ => Outcome::Retry(format!("서버 응답 {status}")),
        }
    }
}

/// 전송 루프. 창이 닫힐 때마다 `rx`로 batch가 오고, 응답의 간격은 `interval_tx`로 수집 쪽에 알린다.
/// `rx`가 닫히면(종료 신호) 더 보내지 않고, 남은 batch를 버퍼(파일)에 둔 채 끝낸다.
pub async fn run(
    sender: Sender,
    mut buffer: Buffer,
    mut rx: mpsc::Receiver<Telemetry>,
    interval_tx: watch::Sender<u32>,
    mut backoff: Backoff,
) -> Buffer {
    let mut retry_at: Option<Instant> = None;
    loop {
        // 보낼 것이 있고 대기 중이 아니면 바로 보낸다.
        let ready = !buffer.is_empty() && retry_at.is_none_or(|t| t <= Instant::now());
        if ready {
            let closed = drain(
                &sender,
                &mut buffer,
                &mut rx,
                &interval_tx,
                &mut backoff,
                &mut retry_at,
            )
            .await;
            if closed {
                break;
            }
            continue;
        }
        let wait = async {
            match retry_at {
                Some(t) if !buffer.is_empty() => tokio::time::sleep_until(t).await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            m = rx.recv() => match m {
                Some(t) => enqueue(&mut buffer, &t),
                None => break,
            },
            () = wait => {}
        }
    }
    buffer.flush();
    buffer
}

/// 채널에 와 있는 batch를 모두 버퍼로 옮긴다. 채널이 닫혔으면(종료 신호) true.
fn receive_pending(rx: &mut mpsc::Receiver<Telemetry>, buffer: &mut Buffer) -> bool {
    loop {
        match rx.try_recv() {
            Ok(t) => enqueue(buffer, &t),
            Err(mpsc::error::TryRecvError::Empty) => return false,
            Err(mpsc::error::TryRecvError::Disconnected) => return true,
        }
    }
}

fn enqueue(buffer: &mut Buffer, t: &Telemetry) {
    match serde_json::to_string(t) {
        Ok(line) => buffer.push(line),
        Err(e) => tracing::error!(error = %e, "batch 직렬화 실패"),
    }
}

/// 버퍼를 오래된 것부터 보낸다. 한 건 보낼 때마다 채널을 비워 수집 쪽이 막히지 않게 하고,
/// 채널이 닫혔으면(종료 신호) 남은 것은 보내지 않고 true를 돌려준다.
async fn drain(
    sender: &Sender,
    buffer: &mut Buffer,
    rx: &mut mpsc::Receiver<Telemetry>,
    interval_tx: &watch::Sender<u32>,
    backoff: &mut Backoff,
    retry_at: &mut Option<Instant>,
) -> bool {
    while let Some(body) = buffer.front() {
        let outcome = sender.send(body).await;
        match outcome {
            Outcome::Sent(ack) => {
                buffer.pop_front();
                if backoff.attempts() > 0 {
                    tracing::info!(left = buffer.len(), "전송 복구");
                }
                backoff.reset();
                *retry_at = None;
                if let Some(a) = ack {
                    let new = clamp_interval(a.interval_sec);
                    interval_tx.send_if_modified(|cur| {
                        let changed = *cur != new;
                        if changed {
                            tracing::info!(from = *cur, to = new, "서버 지정 전송 간격 적용");
                            *cur = new;
                        }
                        changed
                    });
                    // 값이 같아도 매번 알린다. 신호 작업이 404로 꺼졌을 때 다시 켜는 신호다.
                    if let Some(h) = &sender.heartbeat_tx {
                        h.send_modify(|v| *v = a.heartbeat_sec);
                    }
                    tracing::debug!(applied = a.applied, left = buffer.len(), "전송 완료");
                }
            }
            Outcome::Reject(why) => {
                tracing::error!(%why, "batch를 버림");
                buffer.pop_front();
            }
            Outcome::Retry(why) => {
                let d = backoff.next_delay(rand_u64());
                tracing::warn!(%why, retry_in_ms = d.as_millis() as u64, buffered = buffer.len(), "전송 실패, 나중에 재시도");
                *retry_at = Some(Instant::now() + d);
                return receive_pending(rx, buffer);
            }
        }
        if receive_pending(rx, buffer) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_is_clamped_to_5s_multiples() {
        assert_eq!(clamp_interval(180), 180);
        assert_eq!(clamp_interval(62), 60);
        assert_eq!(clamp_interval(1), 10);
        assert_eq!(clamp_interval(100_000), 600);
    }
}
