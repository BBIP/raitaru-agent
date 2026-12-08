//! Linux 전용 수집기(CPU·메모리·GPU·디스크·네트워크·온도).
//!
//! 5초마다 [`Collector::sample`]을 한 번 부른다. 측정하지 못한 값은 0이 아니라 `None`이고,
//! 이유는 [`Sample::missing`]에 남긴다. 누적 카운터(디스크·네트워크 바이트)는 그대로 돌려주고
//! 차분(rate)은 상위(agent의 `aggregate` 모듈)에서 계산한다.

pub mod host;
pub mod parse;

#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod linux;

pub use raitaru_protocol::telemetry::{FilesystemUsage, GpuVendor, Missing};

/// 한 번 읽은 순간값과 누적 카운터.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    pub host: HostSample,
    pub gpus: Vec<GpuSample>,
    pub disks: Vec<DiskCounters>,
    pub networks: Vec<NetCounters>,
    pub filesystems: Vec<FilesystemUsage>,
    pub missing: Vec<Missing>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostSample {
    /// 첫 호출은 비교 대상이 없어 `None`이다.
    pub cpu_pct: Option<f64>,
    pub ram_used_bytes: Option<u64>,
    pub ram_available_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    pub uptime_sec: Option<u64>,
    /// hwmon CPU 센서 중 최댓값.
    pub cpu_temp_c: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuSample {
    /// NVIDIA는 UUID, AMD는 `unique_id` 또는 `pci-<주소>`.
    pub id: String,
    pub vendor: GpuVendor,
    pub name: Option<String>,
    pub util_pct: Option<f64>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub temperature_c: Option<f64>,
    pub power_w: Option<f64>,
}

/// 블록 장치 누적 읽기·쓰기 바이트(`/proc/diskstats`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskCounters {
    pub device: String,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

/// 인터페이스 누적 수신·송신 바이트.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetCounters {
    pub interface: String,
    pub is_virtual: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[cfg(target_os = "linux")]
pub(crate) fn missing(metric: impl Into<String>, reason: impl Into<String>) -> Missing {
    Missing {
        metric: metric.into(),
        reason: reason.into(),
    }
}

#[derive(Debug)]
pub enum CollectError {
    Unsupported,
}

impl std::error::Error for CollectError {}

impl std::fmt::Display for CollectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("이 운영체제에서는 수집할 수 없음(Linux 전용)"),
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::Collector;

/// Linux가 아닌 곳(macOS 등)에서도 workspace가 빌드되도록 두는 빈 구현.
#[cfg(not(target_os = "linux"))]
pub struct Collector;

#[cfg(not(target_os = "linux"))]
impl Collector {
    pub fn new() -> Result<Self, CollectError> {
        Err(CollectError::Unsupported)
    }

    pub fn sample(&mut self) -> Sample {
        Sample::default()
    }
}

/// 부팅 세션 ID. 읽지 못하면 `None`.
pub fn boot_id() -> Option<String> {
    std::fs::read_to_string(host::path("/proc/sys/kernel/random/boot_id"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// 부팅 후 경과 밀리초(`/proc/uptime`, suspend 포함). sequence의 바탕이다.
pub fn uptime_ms() -> Option<u64> {
    std::fs::read_to_string(host::path("/proc/uptime"))
        .ok()
        .and_then(|s| parse::uptime_secs(&s))
        .map(|s| (s * 1000.0) as u64)
}

/// Agent 자신의 RSS(KiB)와 누적 CPU 시간(clock tick). 검증·로그용.
pub fn self_usage() -> (Option<u64>, Option<u64>) {
    let rss = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| parse::vm_rss_kb(&s));
    let ticks = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| parse::cpu_ticks(&s));
    (rss, ticks)
}
