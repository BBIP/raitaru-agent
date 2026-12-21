//! Agent 설정. 환경 변수로 받는다(systemd `EnvironmentFile=/etc/raitaru-agent/agent.env`).
//! 기본값은 모두 환경 변수로 바꿀 수 있다.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};

/// credential 파일 기본 위치(`install.sh`와 같음).
pub const DEFAULT_CREDENTIAL_FILE: &str = "/etc/raitaru-agent/credential";

/// 앞뒤 공백을 자르고, 비었으면 `None`.
pub(crate) fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// 서버 주소를 확인한다. 끝의 `/`는 뗀다. `name`은 오류 메시지에 쓸 설정 이름.
/// 등록 토큰과 credential이 평문으로 나가지 않도록 https만 받는다. 예외 설정은 두지 않는다.
pub(crate) fn https_url(raw: Option<String>, name: &str) -> anyhow::Result<String> {
    let url = non_empty(raw)
        .map(|s| s.trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .with_context(|| format!("{name}이 필요함"))?;
    if !url.starts_with("https://") {
        bail!("{name}은 https:// 로 시작해야 함");
    }
    Ok(url)
}

#[derive(Debug, Clone)]
pub struct Config {
    /// 예: `https://api.raitaru.example`. `/api/v1/agent/telemetry`를 붙여 보낸다.
    pub server_url: String,
    /// `raitaru-agent enroll`이 만드는 credential 파일(권한 600). 있으면 이것을 쓴다.
    pub credential_file: PathBuf,
    /// 개발용 고정 토큰. credential 파일이 없을 때만 쓴다.
    pub dev_token: Option<String>,
    /// 첫 응답 전까지의 전송 간격. 이후에는 서버 응답 `interval_sec`을 따른다.
    pub initial_interval_sec: u32,
    /// 재전송 버퍼(JSON Lines). `None`이면 메모리에만 둔다.
    pub buffer_path: Option<PathBuf>,
    pub buffer_max_batches: usize,
    pub buffer_max_bytes: usize,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub request_timeout: Duration,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let num = |k: &str, default: u64| -> anyhow::Result<u64> {
            match get(k).filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse()
                    .with_context(|| format!("{k} 값이 숫자가 아님")),
                None => Ok(default),
            }
        };
        let server_url = https_url(get("RAITARU_SERVER_URL"), "RAITARU_SERVER_URL")?;
        let buffer_path = match get("RAITARU_BUFFER_PATH") {
            Some(p) if p.trim().is_empty() => None,
            Some(p) => Some(PathBuf::from(p.trim())),
            None => Some(PathBuf::from("/var/lib/raitaru-agent/buffer.jsonl")),
        };
        let int = |k: &str, default: u64| -> anyhow::Result<u32> {
            u32::try_from(num(k, default)?).with_context(|| format!("{k} 값이 너무 큼"))
        };
        let size = |k: &str, default: u64| -> anyhow::Result<usize> {
            usize::try_from(num(k, default)?).with_context(|| format!("{k} 값이 너무 큼"))
        };
        Ok(Self {
            server_url,
            credential_file: non_empty(get("RAITARU_CREDENTIAL_FILE"))
                .map_or_else(|| PathBuf::from(DEFAULT_CREDENTIAL_FILE), PathBuf::from),
            dev_token: non_empty(get("RAITARU_DEV_TOKEN")),
            initial_interval_sec: int("RAITARU_INTERVAL_SEC", 60)?,
            buffer_path,
            // 60초 간격이면 약 12시간 분량.
            buffer_max_batches: size("RAITARU_BUFFER_MAX_BATCHES", 720)?,
            buffer_max_bytes: size("RAITARU_BUFFER_MAX_BYTES", 4 * 1024 * 1024)?,
            backoff_base: Duration::from_secs(num("RAITARU_BACKOFF_BASE_SEC", 5)?.max(1)),
            backoff_max: Duration::from_secs(num("RAITARU_BACKOFF_MAX_SEC", 300)?.max(1)),
            request_timeout: Duration::from_secs(num("RAITARU_REQUEST_TIMEOUT_SEC", 15)?.max(1)),
        })
    }

    pub fn telemetry_url(&self) -> String {
        format!("{}/api/v1/agent/telemetry", self.server_url)
    }

    pub fn heartbeat_url(&self) -> String {
        format!("{}/api/v1/agent/heartbeat", self.server_url)
    }

    /// 매 요청마다 읽는다(credential이 바뀌어도 재시작 없이 반영).
    /// 파일이 없으면 dev 토큰을 쓴다. 파일이 있는데 읽지 못하면 경고를 남기고 인증 없이 보낸다.
    pub fn bearer_token(&self) -> Option<String> {
        match self.read_credential() {
            Ok(Some(t)) => Some(t),
            Ok(None) => self.dev_token.clone(),
            Err(e) => {
                tracing::warn!(error = %e, path = %self.credential_file.display(), "credential 파일을 읽지 못함");
                None
            }
        }
    }

    /// 시작할 때 쓰는 인증 방식을 확인한다. credential 파일이 있는데 읽을 수 없으면 오류다.
    pub fn auth_mode(&self) -> anyhow::Result<&'static str> {
        let cred = self.read_credential().with_context(|| {
            format!(
                "credential 파일을 읽을 수 없음({}). 소유자와 권한(600)을 확인하세요",
                self.credential_file.display()
            )
        })?;
        Ok(match (cred, &self.dev_token) {
            (Some(_), _) => "credential",
            (None, Some(_)) => "dev_token",
            (None, None) => "none",
        })
    }

    /// 파일이 없으면 `Ok(None)`. 비어 있어도 `Ok(None)`.
    fn read_credential(&self) -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(&self.credential_file) {
            Ok(s) => Ok(Some(s.trim().to_owned()).filter(|s| !s.is_empty())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> anyhow::Result<Config> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn requires_server_url() {
        assert!(cfg(&[]).is_err());
        assert!(cfg(&[("RAITARU_SERVER_URL", "ftp://x")]).is_err());
        assert!(cfg(&[("RAITARU_SERVER_URL", "http://x")]).is_err());
    }

    #[test]
    fn defaults_and_overrides() {
        let c = cfg(&[
            ("RAITARU_SERVER_URL", "https://api.example/"),
            ("RAITARU_DEV_TOKEN", "dev"),
            ("RAITARU_BUFFER_PATH", ""),
            ("RAITARU_CREDENTIAL_FILE", "/nonexistent/credential"),
        ])
        .unwrap();
        assert_eq!(
            c.telemetry_url(),
            "https://api.example/api/v1/agent/telemetry"
        );
        assert_eq!(c.buffer_path, None);
        assert_eq!(c.initial_interval_sec, 60);
        assert_eq!(c.bearer_token().as_deref(), Some("dev"));
        assert_eq!(c.auth_mode().unwrap(), "dev_token");
    }

    #[test]
    fn rejects_out_of_range_numbers_and_blank_credential_path() {
        let too_big = (u64::from(u32::MAX) + 60).to_string();
        assert!(
            cfg(&[
                ("RAITARU_SERVER_URL", "https://x"),
                ("RAITARU_INTERVAL_SEC", too_big.as_str())
            ])
            .is_err()
        );
        let c = cfg(&[
            ("RAITARU_SERVER_URL", "https://x"),
            ("RAITARU_CREDENTIAL_FILE", "  "),
        ])
        .unwrap();
        assert_eq!(c.credential_file, PathBuf::from(DEFAULT_CREDENTIAL_FILE));
    }
}
