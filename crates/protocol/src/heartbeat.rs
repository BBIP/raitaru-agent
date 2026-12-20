//! Agent 생존 신호 API(`POST /api/v1/agent/heartbeat`) 응답.
//!
//! 요청 본문은 없다. 서버는 credential로 서버를 알아내고 수신 시각만 기록한다.

use serde::{Deserialize, Serialize};

/// `POST /agent/heartbeat` 응답. 신호 간격은 서버가 정한다(클라이언트 값을 믿지 않음).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatAck {
    /// 다음 신호까지의 간격(초). 0이면 신호를 보내지 않는다.
    pub heartbeat_sec: u32,
}
