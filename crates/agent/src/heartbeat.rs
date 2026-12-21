//! 생존 신호. 지표 전송과 따로 돌며 `POST /api/v1/agent/heartbeat`(본문 없음)를 보낸다.
//!
//! 간격은 서버가 정한다. 지표 응답(`TelemetryAck.heartbeat_sec`)은 `watch` 채널로, 신호 응답
//! (`HeartbeatAck.heartbeat_sec`)은 이 작업 안에서 바로 반영한다. 0이면 보내지 않는다.
//! 시작할 때는 0(꺼짐)이고 첫 지표 응답에서 켜진다(첫 창은 무작위로 짧다). 옛 서버는 값을 주지 않으므로 계속 꺼져 있다.
//! 실패해도 다시 보내거나 버퍼에 넣지 않는다. 다음 주기에 새로 보낸다.

use std::time::Duration;

use raitaru_protocol::HeartbeatAck;
use reqwest::StatusCode;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::Config;
use crate::sender::{client_build_error, client_builder};

/// 서버가 준 신호 간격을 안전 범위(5~600초)로 자른다. 0은 끄기로 그대로 둔다.
pub fn clamp_heartbeat(sec: u32) -> u32 {
    if sec == 0 { 0 } else { sec.clamp(5, 600) }
}

/// 신호 한 번의 결과.
#[derive(Debug)]
pub enum Beat {
    /// 받음. 응답 본문을 해석하지 못하면 `None`.
    Ok(Option<HeartbeatAck>),
    /// 신호를 끈다(404: 옛 서버, 401·403: credential 문제는 지표 경로에 맡김). 다음 지표 응답을 기다린다.
    Off(String),
    /// 일시적 실패(네트워크, 5xx, 429 등). 다음 주기에 다시 보낸다.
    Fail(String),
}

/// 신호 결과로 다음 간격을 정한다.
pub fn after_beat(current: u32, beat: &Beat) -> u32 {
    match beat {
        Beat::Ok(Some(a)) => clamp_heartbeat(a.heartbeat_sec),
        Beat::Ok(None) | Beat::Fail(_) => current,
        Beat::Off(_) => 0,
    }
}

pub struct Heartbeat {
    client: reqwest::Client,
    url: String,
    cfg: Config,
}

impl Heartbeat {
    pub fn new(cfg: Config) -> anyhow::Result<Self> {
        let client = client_builder(cfg.request_timeout)
            .pool_idle_timeout(Duration::from_secs(900))
            .pool_max_idle_per_host(1)
            .build()
            .map_err(client_build_error)?;
        Ok(Self {
            client,
            url: cfg.heartbeat_url(),
            cfg,
        })
    }

    async fn send(&self) -> Beat {
        let mut req = self.client.post(&self.url).body("");
        if let Some(t) = self.cfg.bearer_token() {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return Beat::Fail(format!("요청 실패: {e}")),
        };
        let status = resp.status();
        if status.is_success() {
            return Beat::Ok(resp.json::<HeartbeatAck>().await.ok());
        }
        match status {
            StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Beat::Off(format!("서버 응답 {status}"))
            }
            _ => Beat::Fail(format!("서버 응답 {status}")),
        }
    }
}

/// 신호 루프. `rx`는 지표 응답의 `heartbeat_sec`(값이 같아도 응답마다 알림)이다.
/// 보내는 쪽(전송 작업)이 끝나면 함께 끝난다. 종료 신호 때는 main이 abort한다.
pub async fn run(hb: Heartbeat, mut rx: watch::Receiver<u32>) {
    let mut sec = clamp_heartbeat(*rx.borrow_and_update());
    let mut next_at = Instant::now() + Duration::from_secs(u64::from(sec));
    // 같은 실패가 이어지면 첫 번째만 warn, 나머지는 debug로 남긴다.
    let mut failures: u32 = 0;
    loop {
        let wait = async {
            if sec == 0 {
                std::future::pending::<()>().await;
            } else {
                tokio::time::sleep_until(next_at).await;
            }
        };
        tokio::select! {
            r = rx.changed() => {
                if r.is_err() {
                    return;
                }
                let new = clamp_heartbeat(*rx.borrow_and_update());
                if new != sec {
                    tracing::info!(from = sec, to = new, "서버 지정 생존 신호 간격 적용");
                    sec = new;
                    next_at = Instant::now() + Duration::from_secs(u64::from(sec));
                }
            }
            () = wait => {
                let beat = hb.send().await;
                match &beat {
                    Beat::Ok(_) => {
                        if failures > 0 {
                            tracing::info!(failures, "생존 신호 복구");
                        }
                        failures = 0;
                    }
                    Beat::Off(why) => {
                        tracing::warn!(%why, "생존 신호 끔. 다음 지표 응답의 간격을 기다림");
                        failures = 0;
                    }
                    Beat::Fail(why) => {
                        failures = failures.saturating_add(1);
                        if failures == 1 {
                            tracing::warn!(%why, "생존 신호 실패, 다음 주기에 다시 보냄");
                        } else {
                            tracing::debug!(%why, failures, "생존 신호 실패");
                        }
                    }
                }
                let new = after_beat(sec, &beat);
                if new != sec && new != 0 {
                    tracing::info!(from = sec, to = new, "서버 지정 생존 신호 간격 적용");
                }
                sec = new;
                next_at = Instant::now() + Duration::from_secs(u64::from(sec));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_is_clamped_and_zero_means_off() {
        assert_eq!(clamp_heartbeat(0), 0);
        assert_eq!(clamp_heartbeat(1), 5);
        assert_eq!(clamp_heartbeat(10), 10);
        assert_eq!(clamp_heartbeat(100_000), 600);
    }

    #[test]
    fn beat_outcome_decides_next_interval() {
        let ack = |s| Beat::Ok(Some(HeartbeatAck { heartbeat_sec: s }));
        assert_eq!(after_beat(10, &ack(20)), 20);
        assert_eq!(after_beat(10, &ack(0)), 0);
        assert_eq!(after_beat(10, &Beat::Ok(None)), 10);
        assert_eq!(after_beat(10, &Beat::Fail("503".into())), 10);
        // 404(옛 서버)·401·403은 끄고 다음 지표 응답을 기다린다.
        assert_eq!(after_beat(10, &Beat::Off("404".into())), 0);
    }
}
