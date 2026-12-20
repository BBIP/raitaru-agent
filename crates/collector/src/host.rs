//! 호스트 루트 경로 바꾸기(컨테이너에서 실행할 때).
//!
//! `RAITARU_HOST_ROOT=/host`이면 Agent가 직접 읽는 `/proc`·`/sys`·`/etc` 파일을 그 아래에서 읽고,
//! 파일시스템 목록은 그 아래에 마운트된 것만 골라 앞부분을 떼어 낸다. 비어 있거나 `/`이면
//! 지금과 똑같이 동작한다. sysinfo는 경로를 바꿀 수 없어 CPU·메모리·부하·네트워크 바이트는
//! 컨테이너의 `/proc`·`/sys`를 그대로 읽는다(커널 전역 값이거나 `network_mode: host`로 같아짐).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const HOST_ROOT_ENV: &str = "RAITARU_HOST_ROOT";

/// 설정된 호스트 루트. 없으면 `None`(호스트에서 바로 실행).
pub fn root() -> Option<&'static Path> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| parse_root(std::env::var_os(HOST_ROOT_ENV)))
        .as_deref()
}

fn parse_root(v: Option<OsString>) -> Option<PathBuf> {
    let p = PathBuf::from(v?);
    (!p.as_os_str().is_empty() && p != Path::new("/")).then_some(p)
}

/// 호스트 기준 절대 경로(`/proc/diskstats` 등)를 실제로 읽을 경로로 바꾼다.
pub fn path(abs: &str) -> PathBuf {
    join(root(), abs)
}

fn join(root: Option<&Path>, abs: &str) -> PathBuf {
    match root {
        Some(r) => r.join(abs.trim_start_matches('/')),
        None => PathBuf::from(abs),
    }
}

/// 컨테이너 안 마운트 경로 → 호스트 마운트 경로. 루트 밖이면 `None`(컨테이너 자신의 마운트).
pub fn strip(root: &Path, mount: &Path) -> Option<String> {
    let rest = mount.strip_prefix(root).ok()?;
    Some(Path::new("/").join(rest).display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_slash_root_means_none() {
        assert_eq!(parse_root(None), None);
        assert_eq!(parse_root(Some("".into())), None);
        assert_eq!(parse_root(Some("/".into())), None);
        assert_eq!(parse_root(Some("/host".into())), Some("/host".into()));
    }

    #[test]
    fn join_prefixes_only_with_root() {
        assert_eq!(join(None, "/proc/diskstats"), Path::new("/proc/diskstats"));
        assert_eq!(
            join(Some(Path::new("/host")), "/proc/diskstats"),
            Path::new("/host/proc/diskstats")
        );
    }

    #[test]
    fn strip_maps_mounts_under_root() {
        let r = Path::new("/host");
        assert_eq!(strip(r, Path::new("/host")).as_deref(), Some("/"));
        assert_eq!(strip(r, Path::new("/host/data")).as_deref(), Some("/data"));
        assert_eq!(strip(r, Path::new("/etc/hosts")), None);
        // 이름만 같은 경로(`/hostdata`)는 루트 아래가 아니다.
        assert_eq!(strip(r, Path::new("/hostdata")), None);
    }
}
