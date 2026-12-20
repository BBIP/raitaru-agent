//! 검증용 목업 수신기. `POST /api/v1/agent/telemetry`를 받아 `Telemetry::validate`로 검사하고 한 줄 요약을 찍는다.
//! 사용법: `cargo run -p raitaru-agent --example mock_receiver -- [주소=0.0.0.0:8080] [interval_sec=10]`
//! 운영 경로에서 쓰지 않는다.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use raitaru_protocol::telemetry::Limits;
use raitaru_protocol::{Telemetry, TelemetryAck};

async fn telemetry(
    State(interval): State<u32>,
    body: String,
) -> Result<Json<TelemetryAck>, (StatusCode, String)> {
    let t: Telemetry = serde_json::from_str(&body).map_err(|e| {
        println!("INVALID_JSON {e}");
        (StatusCode::BAD_REQUEST, e.to_string())
    })?;
    if let Err(e) = t.validate(&Limits::default()) {
        println!("INVALID seq={} {e}", t.sequence);
        return Err((StatusCode::BAD_REQUEST, e.to_string()));
    }
    println!(
        "OK seq={} batch={} start={} end={} samples={} cpu_avg={:?} cpu_valid={} ram_used={:?} temp={:?} uptime={:?} gpus={} disks={} nets={} fs={} missing={} bytes={}",
        t.sequence,
        t.batch_id,
        t.window_start.format("%H:%M:%S"),
        t.window_end.format("%H:%M:%S"),
        t.sample_count,
        t.host.cpu_pct.avg.map(|v| (v * 10.0).round() / 10.0),
        t.host.cpu_pct.valid_count,
        t.host.ram_used_bytes,
        t.host.temperature_c.avg,
        t.host.uptime_sec,
        t.gpus.len(),
        t.disks.len(),
        t.networks.len(),
        t.filesystems.len(),
        t.missing.len(),
        body.len(),
    );
    if std::env::var_os("MOCK_DUMP").is_some() {
        println!("{body}");
    }
    Ok(Json(TelemetryAck {
        applied: true,
        interval_sec: interval,
        policy_version: 1,
        heartbeat_sec: 0,
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "0.0.0.0:8080".into());
    let interval: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);
    let app = axum::Router::new()
        .route("/api/v1/agent/telemetry", post(telemetry))
        .with_state(interval);
    let l = tokio::net::TcpListener::bind(&addr).await.unwrap();
    println!("mock_receiver listening on {addr}, interval_sec={interval}");
    axum::serve(l, app).await.unwrap();
}
