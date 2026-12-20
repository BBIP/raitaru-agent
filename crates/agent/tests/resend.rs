//! 수신기를 내렸다 올렸을 때 버퍼의 batch가 오래된 것부터 재전송되는지, 응답 간격을 따르는지 확인한다.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use chrono::Utc;
use raitaru_agent::backoff::Backoff;
use raitaru_agent::buffer::Buffer;
use raitaru_agent::config::Config;
use raitaru_agent::sender::{self, Sender};
use raitaru_agent::window::Aggregator;
use raitaru_collector::Sample;
use raitaru_protocol::telemetry::Limits;
use raitaru_protocol::{Telemetry, TelemetryAck};
use tokio::sync::{mpsc, watch};

#[derive(Default)]
struct Mock {
    up: AtomicBool,
    got: Mutex<Vec<Telemetry>>,
}

async fn telemetry(
    State(m): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(t): Json<Telemetry>,
) -> Result<Json<TelemetryAck>, StatusCode> {
    if !m.up.load(Ordering::SeqCst) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer dev-token") {
        return Err(StatusCode::UNAUTHORIZED);
    }
    t.validate(&Limits::default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    m.got.lock().unwrap().push(t);
    Ok(Json(TelemetryAck {
        applied: true,
        interval_sec: 30,
        policy_version: 1,
        heartbeat_sec: 0,
    }))
}

fn batch(agg: &mut Aggregator, i: u64) -> Telemetry {
    agg.push(
        Sample::default(),
        Duration::from_secs(5 * i),
        Utc::now(),
        Some(1000 + i),
    );
    agg.close(Some(1000 + i)).unwrap()
}

#[tokio::test]
async fn buffered_batches_resend_oldest_first_after_receiver_returns() {
    let mock = Arc::new(Mock::default());
    let app = axum::Router::new()
        .route("/api/v1/agent/telemetry", post(telemetry))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = Config::from_lookup(|k| match k {
        "RAITARU_SERVER_URL" => Some("https://placeholder.invalid".into()),
        "RAITARU_DEV_TOKEN" => Some("dev-token".into()),
        "RAITARU_CREDENTIAL_FILE" => Some("/nonexistent/credential".into()),
        _ => None,
    })
    .unwrap();
    // 설정(환경 변수)은 https만 받는다. 이 시험은 코드에서만 로컬 평문 수신기로 바꾼다.
    cfg.server_url = format!("http://{addr}");
    let (tx, rx) = mpsc::channel(16);
    let (itx, irx) = watch::channel(60u32);
    let task = tokio::spawn(sender::run(
        Sender::new(cfg).unwrap(),
        Buffer::memory(100, 1 << 20),
        rx,
        itx,
        Backoff::new(Duration::from_millis(50), Duration::from_millis(200)),
    ));

    // 수신기가 내려간 동안 3개를 보낸다.
    let mut agg = Aggregator::new("boot-test".into());
    let sent: Vec<u64> = (0..3)
        .map(|i| batch(&mut agg, i))
        .map(|t| {
            let s = t.sequence;
            tx.try_send(t).unwrap();
            s
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(mock.got.lock().unwrap().is_empty());

    // 수신기를 올리면 오래된 것부터 모두 도착한다.
    mock.up.store(true, Ordering::SeqCst);
    for _ in 0..100 {
        if mock.got.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let got: Vec<u64> = mock
        .got
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.sequence)
        .collect();
    assert_eq!(got, sent);
    assert!(got.windows(2).all(|w| w[0] < w[1]));
    // 서버 응답 간격을 따른다.
    assert_eq!(*irx.borrow(), 30);

    // 정상일 때 새 batch는 바로 간다.
    tx.send(batch(&mut agg, 3)).await.unwrap();
    drop(tx);
    let buf = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(buf.is_empty());
    assert_eq!(mock.got.lock().unwrap().len(), 4);
}
