//! `raitaru-agent enroll`: 일회용 등록 토큰으로 서버에 등록하고 credential 파일을 만든다.
//!
//! 순서: 인자 확인 → 기존 credential 확인 → 임시 파일 생성(쓰기 가능한지 먼저 확인)
//! → `POST /api/v1/agent/enroll` → 임시 파일에 쓰고 fsync → 최종 경로로 옮김.
//! 토큰은 한 번만 쓸 수 있으므로, 실패할 수 있는 로컬 확인은 요청 전에 끝낸다.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use raitaru_collector::host;
use raitaru_protocol::agent::{AgentEnrollRequest, AgentEnrollResponse};
use reqwest::StatusCode;

use crate::config::{https_url, non_empty};
use crate::sender::{client_build_error, client_builder, error_chain};

pub use crate::config::DEFAULT_CREDENTIAL_FILE;

pub const USAGE: &str = "\
사용법:
  raitaru-agent                 수집·전송 모드(환경 변수 설정, systemd가 실행)
  raitaru-agent enroll --server-url <URL> [--token <TOKEN>] [--credential-file <경로>] [--force]
  raitaru-agent --version

enroll: 일회용 등록 토큰으로 이 서버를 등록하고 credential 파일(권한 600)을 만든다.
  --token            없으면 환경 변수 RAITARU_ENROLL_TOKEN을 쓴다(명령줄 인자는 ps에 보이므로 권장)
  --credential-file  기본값 $RAITARU_CREDENTIAL_FILE 또는 /etc/raitaru-agent/credential
  --force            credential 파일이 이미 있어도 덮어씀(기본은 실패)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollArgs {
    pub server_url: String,
    pub token: String,
    pub credential_file: PathBuf,
    pub force: bool,
    /// 등록 요청 ID. 재시도에는 같은 값을 쓴다(응답이 유실돼도 서버가 같은 서버 행에 credential을 다시 발급).
    pub request_id: Option<String>,
}

/// 등록 요청 ID를 만든다: `/dev/urandom` 16바이트를 소문자 hex 32자로. 읽지 못하면 `None`(옛 동작).
pub fn new_request_id() -> Option<String> {
    use std::io::Read;
    let mut b = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .ok()?;
    Some(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// `enroll` 뒤의 인자를 해석한다. `default_cred`는 `--credential-file`이 없을 때 쓸 경로,
/// `env_token`은 `--token`이 없을 때 쓸 토큰(`RAITARU_ENROLL_TOKEN`).
pub fn parse_args(
    args: impl IntoIterator<Item = String>,
    default_cred: PathBuf,
    env_token: Option<String>,
) -> anyhow::Result<EnrollArgs> {
    let mut server_url = None;
    let mut token = None;
    let mut credential_file = None;
    let mut force = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .with_context(|| format!("{name} 뒤에 값이 필요함"))
        };
        match a.as_str() {
            "--server-url" => server_url = Some(value("--server-url")?),
            "--token" => token = Some(value("--token")?),
            "--credential-file" => {
                credential_file = Some(PathBuf::from(value("--credential-file")?))
            }
            "--force" => force = true,
            other => bail!("알 수 없는 인자: {other}"),
        }
    }
    let server_url = https_url(server_url, "--server-url")?;
    let token =
        non_empty(token.or(env_token)).context("--token 또는 RAITARU_ENROLL_TOKEN이 필요함")?;
    Ok(EnrollArgs {
        server_url,
        token,
        credential_file: credential_file.unwrap_or(default_cred),
        force,
        request_id: new_request_id(),
    })
}

/// `/etc/os-release` 내용에서 `PRETTY_NAME` 값을 꺼낸다(따옴표·간단한 역슬래시 이스케이프 처리).
fn parse_pretty_name(os_release: &str) -> Option<String> {
    let raw = os_release
        .lines()
        .filter_map(|l| l.trim().strip_prefix("PRETTY_NAME="))
        .next_back()?
        .trim();
    let v = match raw.as_bytes().first() {
        Some(q @ (b'"' | b'\'')) => {
            let inner = raw[1..].strip_suffix(*q as char).unwrap_or(&raw[1..]);
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' && *q == b'"' {
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                } else {
                    out.push(c);
                }
            }
            out
        }
        _ => raw.to_owned(),
    };
    clean(&v, 128)
}

/// 제어 문자를 빼고 앞뒤 공백을 자른 뒤 `max` 바이트 이하로(문자 경계) 줄인다. 서버 길이 제한에 맞춘다.
fn clean(s: &str, max: usize) -> Option<String> {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let mut s = s.trim();
    while s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s = s[..end].trim_end();
    }
    (!s.is_empty()).then(|| s.to_owned())
}

/// 커널 호스트명은 UTS 네임스페이스 값이라 컨테이너에서는 `network_mode: host`(UTS 공유)여야 호스트 값이다.
fn hostname() -> Option<String> {
    ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|p| {
            std::fs::read_to_string(host::path(p))
                .ok()
                .and_then(|s| clean(&s, 255))
        })
}

fn os_name() -> Option<String> {
    ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|p| {
            std::fs::read_to_string(host::path(p))
                .ok()
                .and_then(|s| parse_pretty_name(&s))
        })
}

/// 최종 경로 옆에 권한 600 임시 파일을 만든다. 디렉터리가 없거나 쓸 수 없으면 여기서 실패한다.
fn create_temp(dst: &Path) -> anyhow::Result<(PathBuf, File)> {
    let dir = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dst
        .file_name()
        .context("credential 파일 경로가 잘못됨")?
        .to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp.{}", std::process::id()));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| {
            format!(
                "credential 임시 파일을 만들 수 없음: {}. 디렉터리가 있는지, 실행 사용자에게 쓰기 권한이 있는지 확인",
                tmp.display()
            )
        })?;
    Ok((tmp, f))
}

/// 임시 파일에 쓰고 fsync한 뒤 `dst`로 옮긴다. `force`가 아니면 이미 있는 파일을 덮어쓰지 않는다.
/// 실패하면 임시 파일은 남겨 두고 오류에 경로를 적는다(토큰은 이미 소모됐으므로 credential을 잃지 않게).
fn commit(tmp: &Path, mut f: File, dst: &Path, content: &str, force: bool) -> anyhow::Result<()> {
    let keep = |e: std::io::Error, what: &str| {
        anyhow!(
            "{what}: {e}. 발급받은 credential은 {}에 남아 있음. 직접 {}로 옮기고 권한 600으로 두세요",
            tmp.display(),
            dst.display()
        )
    };
    f.write_all(content.as_bytes())
        .and_then(|()| f.write_all(b"\n"))
        .and_then(|()| f.sync_all())
        .map_err(|e| keep(e, "credential 쓰기 실패"))?;
    drop(f);
    if force {
        std::fs::rename(tmp, dst).map_err(|e| keep(e, "credential 파일 교체 실패"))?;
    } else {
        // 하드 링크는 대상이 있으면 실패하므로 확인과 생성이 한 번에 된다.
        std::fs::hard_link(tmp, dst).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                keep(e, "credential 파일이 그 사이 생김(덮어쓰려면 --force)")
            } else {
                keep(e, "credential 파일 생성 실패")
            }
        })?;
        let _ = std::fs::remove_file(tmp);
    }
    if let Some(dir) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        // rename을 디스크에 남긴다. 실패해도 파일은 이미 제자리에 있다.
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// 다시 시도하면 성공할 수 있는 등록 실패: 서버에 연결하지 못함, 서버 5xx, 429.
/// 토큰 만료·사용됨, 요청 거부, 로컬 파일 문제는 여기에 들지 않는다(다시 해도 같은 결과).
#[derive(Debug)]
struct Temporary(String);

impl std::fmt::Display for Temporary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Temporary {}

/// `run`의 오류가 다시 시도할 만한 것인지.
pub fn is_temporary(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Temporary>().is_some()
}

fn is_temporary_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

/// 서버 오류 응답(`{"error":{"code","message","request_id"}}`)을 사용자용 문장으로 바꾼다.
fn describe_error(status: StatusCode, body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let err = &v["error"];
    let code = err["code"].as_str().unwrap_or("");
    let message = err["message"].as_str().unwrap_or("");
    let rid = err["request_id"]
        .as_str()
        .map(|r| format!(" (request_id {r})"))
        .unwrap_or_default();
    let detail = if message.is_empty() {
        String::new()
    } else {
        format!(" 서버 메시지: {message}.")
    };
    let head = match (status, code) {
        (_, "server_limit_reached") => {
            "서버 등록 한도에 도달했습니다. 웹 대시보드에서 쓰지 않는 서버를 삭제한 뒤 다시 시도하세요(토큰은 아직 유효할 수 있음).".to_owned()
        }
        (StatusCode::UNAUTHORIZED, _) => {
            "등록 토큰이 만료됐거나 이미 사용됐습니다. 웹 대시보드에서 설치 명령을 새로 받아 다시 실행하세요.".to_owned()
        }
        (StatusCode::FORBIDDEN, _) => "등록이 거부됐습니다(웹 대시보드에서 계정 상태 확인 필요).".to_owned(),
        (StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY, _) => {
            "서버가 등록 요청 형식을 거부했습니다. Agent 버전이 서버와 맞는지 확인하세요.".to_owned()
        }
        (StatusCode::NOT_FOUND, _) => {
            "등록 주소를 찾지 못했습니다. --server-url이 Raitaru API 주소인지 확인하세요.".to_owned()
        }
        (StatusCode::TOO_MANY_REQUESTS, _) => "요청이 많습니다. 잠시 후 다시 시도하세요.".to_owned(),
        (s, _) if s.is_server_error() => {
            format!("서버 오류({s}). 잠시 후 다시 시도하세요(토큰은 아직 유효할 수 있음).")
        }
        (s, _) => format!("예상하지 못한 응답({s})."),
    };
    format!("{head}{detail}{rid}")
}

/// 등록을 실행한다. 성공하면 표준 출력에 결과를 한 줄 적는다.
pub async fn run(args: EnrollArgs) -> anyhow::Result<()> {
    if !args.force && args.credential_file.exists() {
        bail!(
            "credential 파일이 이미 있습니다: {}. 이미 등록된 서버입니다. 다시 등록하려면 --force",
            args.credential_file.display()
        );
    }
    let (tmp, file) = create_temp(&args.credential_file)?;
    let res = request(&args).await;
    let resp = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    commit(
        &tmp,
        file,
        &args.credential_file,
        &resp.credential,
        args.force,
    )?;
    println!(
        "등록 완료: server_id={} interval_sec={} credential={}",
        resp.server_id,
        resp.interval_sec,
        args.credential_file.display()
    );
    Ok(())
}

/// `raitaru-agent enroll` 명령용: 일시적 실패(연결 실패·5xx·429)면 같은 요청 ID로 3초·10초·30초 뒤 세 번 더 시도한다(사용자 결정 2026-12-21. 배포 중 30초 넘게 멈출 수 있음).
/// 응답이 유실돼 토큰이 이미 쓰였어도 서버가 같은 서버 행에 credential을 다시 발급한다.
pub async fn run_with_retry(args: EnrollArgs) -> anyhow::Result<()> {
    const WAITS: [u64; 3] = [3, 10, 30];
    let mut waits = WAITS.iter();
    loop {
        let Err(e) = run(args.clone()).await else {
            return Ok(());
        };
        match waits.next() {
            Some(&s) if is_temporary(&e) => {
                eprintln!("raitaru-agent enroll: {e:#}. {s}초 뒤 다시 시도");
                tokio::time::sleep(Duration::from_secs(s)).await;
            }
            _ => return Err(e),
        }
    }
}

async fn request(args: &EnrollArgs) -> anyhow::Result<AgentEnrollResponse> {
    let client = client_builder(Duration::from_secs(30))
        .build()
        .map_err(client_build_error)?;
    let url = format!("{}/api/v1/agent/enroll", args.server_url);
    let body = AgentEnrollRequest {
        token: args.token.clone(),
        hostname: hostname(),
        os: os_name(),
        arch: Some(std::env::consts::ARCH.to_owned()),
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        request_id: args.request_id.clone(),
    };
    let resp = client.post(&url).json(&body).send().await.map_err(|e| {
        Temporary(format!(
            "서버에 연결하지 못했습니다({url}): {}. 주소, DNS, 방화벽(443 아웃바운드), 시스템 시계, CA 인증서를 확인하세요",
            error_chain(&e)
        ))
    })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if is_temporary_status(status) {
        return Err(Temporary(describe_error(status, &text)).into());
    }
    if !status.is_success() {
        bail!("{}", describe_error(status, &text));
    }
    serde_json::from_str::<AgentEnrollResponse>(&text)
        .context("등록 응답을 해석하지 못함(서버·Agent 버전 불일치 가능)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn parses_args() {
        let a = parse_args(
            s(&["--server-url", "https://api.example/", "--token", " t1 "]),
            "/d/cred".into(),
            None,
        )
        .unwrap();
        assert_eq!(a.server_url, "https://api.example");
        assert_eq!(a.token, "t1");
        assert_eq!(a.credential_file, PathBuf::from("/d/cred"));
        assert!(!a.force);

        let a = parse_args(
            s(&[
                "--token",
                "t",
                "--force",
                "--credential-file",
                "/x",
                "--server-url",
                "https://h",
            ]),
            "/d".into(),
            None,
        )
        .unwrap();
        assert_eq!(a.credential_file, PathBuf::from("/x"));
        assert!(a.force);

        // --token이 없으면 환경 변수 토큰, 둘 다 있으면 --token.
        let a = parse_args(
            s(&["--server-url", "https://h"]),
            "/d".into(),
            Some("env".into()),
        );
        assert_eq!(a.unwrap().token, "env");
        let a = parse_args(
            s(&["--server-url", "https://h", "--token", "arg"]),
            "/d".into(),
            Some("env".into()),
        );
        assert_eq!(a.unwrap().token, "arg");
    }

    #[test]
    fn rejects_bad_args() {
        let d = || PathBuf::from("/d");
        assert!(parse_args(s(&["--token", "t"]), d(), None).is_err());
        assert!(parse_args(s(&["--server-url", "https://h"]), d(), None).is_err());
        assert!(parse_args(s(&["--server-url", "ftp://h", "--token", "t"]), d(), None).is_err());
        assert!(parse_args(s(&["--server-url", "http://h", "--token", "t"]), d(), None).is_err());
        assert!(parse_args(s(&["--server-url", "https://h", "--token"]), d(), None).is_err());
        assert!(
            parse_args(
                s(&["--server-url", "https://h", "--token", "t", "-x"]),
                d(),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn request_id_is_32_hex() {
        let a = new_request_id().unwrap();
        assert!(raitaru_protocol::agent::valid_enroll_request_id(&a), "{a}");
        assert_ne!(Some(a), new_request_id());
    }

    #[test]
    fn parses_os_release() {
        let ubuntu = "NAME=\"Ubuntu\"\nVERSION_ID=\"22.04\"\nPRETTY_NAME=\"Ubuntu 22.04.4 LTS\"\nID=ubuntu\n";
        assert_eq!(
            parse_pretty_name(ubuntu).as_deref(),
            Some("Ubuntu 22.04.4 LTS")
        );
        assert_eq!(
            parse_pretty_name("PRETTY_NAME='Alpine Linux v3.20'").as_deref(),
            Some("Alpine Linux v3.20")
        );
        assert_eq!(
            parse_pretty_name("PRETTY_NAME=Arch").as_deref(),
            Some("Arch")
        );
        assert_eq!(
            parse_pretty_name(r#"PRETTY_NAME="say \"hi\"""#).as_deref(),
            Some("say \"hi\"")
        );
        assert_eq!(parse_pretty_name("NAME=x\nPRETTY_NAME=\"\""), None);
        assert_eq!(parse_pretty_name("NAME=x"), None);
        let long = format!("PRETTY_NAME=\"{}\"", "가".repeat(100));
        let v = parse_pretty_name(&long).unwrap();
        assert!(v.len() <= 128 && v.chars().all(|c| c == '가'));
    }

    #[test]
    fn describes_errors() {
        let b =
            r#"{"error":{"code":"server_limit_reached","message":"한도 2대","request_id":"r1"}}"#;
        let m = describe_error(StatusCode::FORBIDDEN, b);
        assert!(m.contains("한도") && m.contains("r1"), "{m}");
        let m = describe_error(StatusCode::UNAUTHORIZED, "{}");
        assert!(m.contains("만료"), "{m}");
        let m = describe_error(StatusCode::BAD_GATEWAY, "<html>");
        assert!(m.contains("502"), "{m}");
    }

    #[test]
    fn only_server_errors_and_429_are_temporary() {
        for s in [
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert!(is_temporary_status(s), "{s}");
        }
        for s in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::BAD_REQUEST,
            StatusCode::CONFLICT,
        ] {
            assert!(!is_temporary_status(s), "{s}");
        }
        assert!(is_temporary(&Temporary("x".into()).into()));
        assert!(!is_temporary(&anyhow!("x")));
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("raitaru-enroll-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn writes_credential_0600_without_overwrite() {
        let d = tmpdir("write");
        let dst = d.join("credential");

        let (tmp, f) = create_temp(&dst).unwrap();
        commit(&tmp, f, &dst, "secret1", false).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "secret1\n");
        let mode = std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!tmp.exists());

        // 이미 있으면 덮어쓰지 않고, 임시 파일은 남겨 둔다.
        let (tmp, f) = create_temp(&dst).unwrap();
        let err = commit(&tmp, f, &dst, "secret2", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "secret1\n");
        assert!(tmp.exists());
        std::fs::remove_file(&tmp).unwrap();

        let (tmp, f) = create_temp(&dst).unwrap();
        commit(&tmp, f, &dst, "secret3", true).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "secret3\n");
        let mode = std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn missing_dir_fails_before_request() {
        let d = tmpdir("nodir");
        assert!(create_temp(&d.join("no/such/credential")).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn existing_credential_fails_without_request() {
        let d = tmpdir("exists");
        let dst = d.join("credential");
        std::fs::write(&dst, "old").unwrap();
        let err = run(EnrollArgs {
            // 요청까지 가면 연결 실패 메시지가 나온다. 여기서는 그 전에 멈춰야 한다.
            server_url: "https://127.0.0.1:9".into(),
            token: "t".into(),
            credential_file: dst.clone(),
            force: false,
            request_id: None,
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("이미"), "{err}");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "old");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
