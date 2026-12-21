//! Agent 등록 API(`POST /api/v1/agent/enroll`) 요청·응답.

use serde::{Deserialize, Serialize};

/// `POST /agent/enroll` 요청
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEnrollRequest {
    pub token: String,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub agent_version: String,
    /// 등록 요청 ID(16바이트 무작위, 소문자 hex 32자). Agent가 처음 보낼 때 만들고 재시도에 같은 값을 쓴다.
    /// 응답이 유실돼 같은 토큰으로 다시 오면 서버가 같은 서버 행에 credential을 새로 발급한다.
    /// 옛 Agent는 보내지 않는다(없으면 재시도를 받지 않음).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// 등록 요청 ID 형식: 소문자 hex 32자(16바이트).
pub fn valid_enroll_request_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `POST /agent/enroll` 응답. credential은 이때 한 번만 내려준다.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEnrollResponse {
    pub server_id: String,
    pub credential: String,
    pub interval_sec: u32,
    /// 생존 신호 간격(초). 옛 서버는 보내지 않으므로 없으면 0(신호 안 보냄).
    #[serde(default)]
    pub heartbeat_sec: u32,
}
