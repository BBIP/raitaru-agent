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
}

/// `POST /agent/enroll` 응답. credential은 이때 한 번만 내려준다.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEnrollResponse {
    pub server_id: String,
    pub credential: String,
    pub interval_sec: u32,
}
