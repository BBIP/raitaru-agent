//! Raitaru Agent. 5초마다 수집해 창 통계로 묶고, 서버가 정한 간격마다 전송한다.
//! 인증은 credential 파일(`raitaru-agent enroll`이 만듦) 또는 개발용 고정 토큰(`RAITARU_DEV_TOKEN`).
//!
//! 인자 없이 실행하면 수집·전송 모드, `enroll ...`이면 등록만 하고 끝난다.

use chrono::Utc;
use raitaru_agent::backoff::{Backoff, rand_u64};
use raitaru_agent::buffer::Buffer;
use raitaru_agent::config::Config;
use raitaru_agent::enroll;
use raitaru_agent::heartbeat::{self, Heartbeat};
use raitaru_agent::sender::{self, Sender, clamp_interval};
use raitaru_agent::window::{Aggregator, SAMPLE_INTERVAL};
use raitaru_collector::{Collector, uptime_ms};
use raitaru_protocol::Telemetry;
use raitaru_protocol::telemetry::Limits;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

fn samples_per_window(interval_sec: u32) -> u16 {
    (interval_sec / SAMPLE_INTERVAL.as_secs() as u32).max(1) as u16
}

async fn emit(tx: &mpsc::Sender<Telemetry>, t: Telemetry) {
    if let Err(e) = t.validate(&Limits::default()) {
        // 수집 쪽 버그. 서버도 거부할 것이므로 보내지 않는다.
        tracing::error!(error = %e, sequence = t.sequence, "검증 실패 batch를 버림");
        return;
    }
    tracing::debug!(sequence = t.sequence, samples = t.sample_count, "창 닫음");
    if tx.send(t).await.is_err() {
        tracing::error!("전송 작업이 끝나 batch를 넘기지 못함");
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => run().await,
        Some("enroll") => {
            let default_cred = std::env::var_os("RAITARU_CREDENTIAL_FILE")
                .filter(|v| !v.is_empty())
                .map_or_else(|| enroll::DEFAULT_CREDENTIAL_FILE.into(), Into::into);
            let env_token = std::env::var("RAITARU_ENROLL_TOKEN").ok();
            let res = match enroll::parse_args(args, default_cred, env_token) {
                Ok(a) => enroll::run_with_retry(a).await,
                Err(e) => Err(anyhow::anyhow!("{e}\n\n{}", enroll::USAGE)),
            };
            if let Err(e) = res {
                eprintln!("raitaru-agent enroll: {e:#}");
                std::process::exit(1);
            }
            Ok(())
        }
        Some("-V" | "--version") => {
            println!("raitaru-agent {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h" | "--help") => {
            println!("{}", enroll::USAGE);
            Ok(())
        }
        Some(other) => {
            eprintln!("알 수 없는 명령: {other}\n\n{}", enroll::USAGE);
            std::process::exit(2);
        }
    }
}

/// 종료 신호(SIGTERM·SIGINT) 수신기. 만든 뒤에 온 신호는 놓치지 않는다.
struct Shutdown {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
}

impl Shutdown {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.int.recv() => {}
        }
    }
}

/// 컨테이너 첫 실행용: credential이 없고 `RAITARU_ENROLL_TOKEN`이 있으면 먼저 등록한다.
/// 이미 credential이 있으면 토큰은 무시한다(재시작해도 다시 등록하지 않음).
///
/// 연결 실패·서버 오류처럼 일시적인 실패는 간격을 늘려 가며 다시 시도한다.
/// 토큰 만료·사용됨처럼 다시 해도 같은 실패는 끝내지 않고 오류를 남긴 채 종료 신호를 기다린다.
/// 끝내면 컨테이너 재시작 정책이 같은 토큰으로 등록을 끝없이 반복하기 때문이다.
/// 반환값이 `false`면 등록하지 못한 채 종료 신호를 받은 것이다.
async fn enroll_from_env(cfg: &Config, shutdown: &mut Shutdown) -> bool {
    let Some(token) = std::env::var("RAITARU_ENROLL_TOKEN")
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
    else {
        return true;
    };
    if cfg.credential_file.exists() {
        tracing::info!("credential이 있어 RAITARU_ENROLL_TOKEN은 무시함");
        return true;
    }
    tracing::info!("credential이 없어 RAITARU_ENROLL_TOKEN으로 등록");
    let mut backoff = Backoff::new(cfg.backoff_base, cfg.backoff_max);
    // 재시도 내내 같은 요청 ID를 쓴다(응답이 유실돼도 서버가 같은 서버 행에 credential을 다시 발급)
    let request_id = enroll::new_request_id();
    loop {
        let res = enroll::run(enroll::EnrollArgs {
            server_url: cfg.server_url.clone(),
            token: token.clone(),
            credential_file: cfg.credential_file.clone(),
            force: false,
            request_id: request_id.clone(),
        })
        .await;
        let Err(e) = res else { return true };
        if !enroll::is_temporary(&e) {
            tracing::error!(
                "등록 실패: {e:#}. 같은 토큰으로는 다시 시도하지 않음. \
                 웹 대시보드에서 새 등록 토큰을 받아 RAITARU_ENROLL_TOKEN을 바꾼 뒤 컨테이너를 다시 만드세요"
            );
            shutdown.recv().await;
            return false;
        }
        let delay = backoff.next_delay(rand_u64());
        tracing::warn!(retry_in_s = delay.as_secs(), "등록 실패(일시적): {e:#}");
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = shutdown.recv() => return false,
        }
    }
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = Config::from_env()?;
    // 신호 수신기는 등록 전에 한 번만 만든다(등록을 기다리는 동안 온 신호도 놓치지 않음).
    let mut shutdown = Shutdown::new()?;
    if !enroll_from_env(&cfg, &mut shutdown).await {
        tracing::info!("종료 신호: 등록하지 못한 채 끝냄");
        return Ok(());
    }
    let auth = cfg.auth_mode()?;
    let mut collector = Collector::new()?;
    let boot_id = raitaru_collector::boot_id().unwrap_or_else(|| {
        tracing::warn!("boot_id를 읽지 못함. 임의 ID 사용");
        format!("unknown-{:016x}", rand_u64())
    });
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        schema = raitaru_protocol::SCHEMA_VERSION,
        server = %cfg.server_url,
        %boot_id,
        auth,
        "raitaru-agent 시작"
    );

    let buffer = match &cfg.buffer_path {
        Some(p) => Buffer::open(p.clone(), cfg.buffer_max_batches, cfg.buffer_max_bytes),
        None => Buffer::memory(cfg.buffer_max_batches, cfg.buffer_max_bytes),
    };
    let (tx, rx) = mpsc::channel::<Telemetry>(16);
    let (interval_tx, interval_rx) = watch::channel(clamp_interval(cfg.initial_interval_sec));
    let backoff = Backoff::new(cfg.backoff_base, cfg.backoff_max);
    // 생존 신호 간격. 0(꺼짐)으로 시작해 첫 지표 응답의 heartbeat_sec으로 켠다.
    let (heartbeat_tx, heartbeat_rx) = watch::channel(0u32);
    let heartbeat_task = tokio::spawn(heartbeat::run(Heartbeat::new(cfg.clone())?, heartbeat_rx));
    let send_task = tokio::spawn(sender::run(
        Sender::new(cfg.clone())?.with_heartbeat(heartbeat_tx),
        buffer,
        rx,
        interval_tx,
        backoff,
    ));

    let start = std::time::Instant::now();
    let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
    // suspend 등으로 놓친 tick을 몰아서 실행하지 않는다.
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut agg = Aggregator::new(boot_id);
    // 첫 창은 무작위로 짧게 해서 여러 Agent의 전송 시각을 흩는다(jitter). 이후로는 고정 간격.
    let n = samples_per_window(*interval_rx.borrow());
    let mut target = 1 + (rand_u64() % u64::from(n)) as u16;
    let mut windows: u64 = 0;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let s = collector.sample();
                let up = uptime_ms();
                if let Some(t) = agg.push(s, start.elapsed(), Utc::now(), up) {
                    tracing::info!("시간 점프(suspend·시계 변경) 감지: 창을 일찍 닫음");
                    emit(&tx, t).await;
                }
                if agg.samples() >= target {
                    if let Some(t) = agg.close(up) {
                        emit(&tx, t).await;
                    }
                    target = samples_per_window(*interval_rx.borrow());
                    windows += 1;
                    if windows % 10 == 1 {
                        let (rss_kb, cpu_ticks) = raitaru_collector::self_usage();
                        tracing::info!(windows, ?rss_kb, ?cpu_ticks, uptime_s = start.elapsed().as_secs(), "agent 자원 사용량");
                    }
                }
            }
            () = shutdown.recv() => break,
        }
    }

    // 생존 신호는 다시 보내지 않으므로 바로 멈춘다.
    heartbeat_task.abort();
    tracing::info!("종료 신호: 남은 창을 버퍼에 넘김");
    if let Some(t) = agg.close(uptime_ms()) {
        emit(&tx, t).await;
    }
    drop(tx);
    let buf = send_task.await?;
    tracing::info!(buffered = buf.len(), "종료");
    Ok(())
}
