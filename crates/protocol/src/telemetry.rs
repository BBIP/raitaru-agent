//! Agent → 서버 telemetry payload (schema v1).
//!
//! 지표를 host / gpu / disk / net 그룹으로 나눈다. 측정할 수 없는 값은 0이 아니라 `None`(JSON null)이다.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 이 크레이트가 만드는 payload의 schema version.
pub const SCHEMA_VERSION: u16 = 1;

/// 한 전송 창 안의 샘플 통계. 평균은 유효 샘플 기준이다.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Stat {
    pub avg: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub latest: Option<f64>,
    /// 창 안에서 값이 있었던 샘플 수.
    pub valid_count: u16,
}

impl Stat {
    /// 값이 하나도 없는 통계(지원하지 않거나 모두 결측).
    pub const MISSING: Stat = Stat {
        avg: None,
        min: None,
        max: None,
        latest: None,
        valid_count: 0,
    };

    fn values(&self) -> [Option<f64>; 4] {
        [self.avg, self.min, self.max, self.latest]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Telemetry {
    pub schema_version: u16,
    /// Agent가 만든 고유 ID. 같은 batch 재전송을 서버가 알아본다.
    pub batch_id: String,
    /// 부팅 세션 ID(`/proc/sys/kernel/random/boot_id`). 재부팅 시 sequence가 다시 시작된다.
    pub boot_id: String,
    /// 같은 boot_id 안에서 단조 증가.
    pub sequence: u64,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub sample_interval_sec: u16,
    pub sample_count: u16,
    pub host: HostMetrics,
    #[serde(default)]
    pub gpus: Vec<GpuMetrics>,
    #[serde(default)]
    pub disks: Vec<DiskMetrics>,
    #[serde(default)]
    pub networks: Vec<NetMetrics>,
    /// 마운트별 용량(최신 상태 표시용, 이력에는 넣지 않음).
    #[serde(default)]
    pub filesystems: Vec<FilesystemUsage>,
    /// 수집하지 못한 지표와 이유.
    #[serde(default)]
    pub missing: Vec<Missing>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostMetrics {
    pub cpu_pct: Stat,
    pub ram_used_bytes: Option<u64>,
    pub ram_available_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    pub uptime_sec: Option<u64>,
    /// CPU 패키지 온도(hwmon 중 CPU 센서의 최댓값). 센서가 없으면 모두 null.
    /// v1에 나중에 더한 필드라 없으면 결측으로 읽는다.
    #[serde(default)]
    pub temperature_c: Stat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuMetrics {
    /// 장치 UUID 등 안정적인 식별자(PCI 주소가 아님).
    pub id: String,
    pub vendor: GpuVendor,
    pub name: Option<String>,
    pub util_pct: Stat,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub temperature_c: Stat,
    pub power_w: Stat,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskMetrics {
    /// 블록 장치명(예: `nvme0n1`).
    pub device: String,
    pub read_bps: Stat,
    pub write_bps: Stat,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetMetrics {
    pub interface: String,
    /// Docker 브리지, veth, VPN 등 가상 인터페이스 여부.
    #[serde(rename = "virtual")]
    pub is_virtual: bool,
    pub rx_bps: Stat,
    pub tx_bps: Stat,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilesystemUsage {
    pub mount: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Missing {
    /// 예: `gpu`, `temperature`, `disk_io`.
    pub metric: String,
    /// 예: `nvml_not_found`, `no_hwmon`, `first_sample`, `counter_reset`.
    pub reason: String,
}

/// 서버 응답. 전송 간격은 서버가 계정 이용 조건에 따라 정한다(클라이언트 값을 믿지 않음).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryAck {
    /// `false`면 중복 또는 오래된 batch라 최신 상태에 반영하지 않았다(재전송 불필요).
    pub applied: bool,
    pub interval_sec: u32,
    pub policy_version: u32,
    /// 생존 신호 간격(초). 옛 서버는 보내지 않으므로 없으면 0(신호 안 보냄).
    #[serde(default)]
    pub heartbeat_sec: u32,
}

/// 서버가 거부할 크기·범위. 서버 설정에 따라 다를 수 있다.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_gpus: usize,
    pub max_disks: usize,
    pub max_networks: usize,
    pub max_filesystems: usize,
    pub max_missing: usize,
    pub max_id_len: usize,
    pub max_sample_count: u16,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_gpus: 16,
            max_disks: 64,
            max_networks: 64,
            max_filesystems: 64,
            max_missing: 64,
            max_id_len: 64,
            // 최대 전송 간격 600초 / 5초.
            max_sample_count: 120,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    #[error("지원하지 않는 schema_version {0}")]
    SchemaVersion(u16),
    #[error("window_end가 window_start보다 앞섬")]
    WindowOrder,
    #[error("{field} 길이 {len}이 한도 {max}를 넘음")]
    TooMany {
        field: &'static str,
        len: usize,
        max: usize,
    },
    #[error("{field} 문자열이 비었거나 너무 김")]
    BadId { field: &'static str },
    #[error("{field} 값이 범위를 벗어남")]
    OutOfRange { field: &'static str },
    #[error("sample_count가 0이거나 한도를 넘음")]
    SampleCount,
}

impl Telemetry {
    /// 타입 이외의 값 검증(크기, 범위, 유한 수). 시각 skew·과거 허용 기간은 서버가 수신 시각으로 따로 본다.
    pub fn validate(&self, limits: &Limits) -> Result<(), ValidationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ValidationError::SchemaVersion(self.schema_version));
        }
        if self.window_end < self.window_start {
            return Err(ValidationError::WindowOrder);
        }
        if self.sample_count == 0 || self.sample_count > limits.max_sample_count {
            return Err(ValidationError::SampleCount);
        }
        check_id("batch_id", &self.batch_id, limits)?;
        check_id("boot_id", &self.boot_id, limits)?;
        check_len("gpus", self.gpus.len(), limits.max_gpus)?;
        check_len("disks", self.disks.len(), limits.max_disks)?;
        check_len("networks", self.networks.len(), limits.max_networks)?;
        check_len(
            "filesystems",
            self.filesystems.len(),
            limits.max_filesystems,
        )?;
        check_len("missing", self.missing.len(), limits.max_missing)?;

        let n = self.sample_count;
        check_stat("host.cpu_pct", &self.host.cpu_pct, n, Some((0.0, 100.0)))?;
        check_stat(
            "host.temperature_c",
            &self.host.temperature_c,
            n,
            Some((-50.0, 200.0)),
        )?;
        for v in [self.host.load1, self.host.load5, self.host.load15] {
            check_value("host.load", v, Some((0.0, 1.0e6)))?;
        }
        for g in &self.gpus {
            check_id("gpus.id", &g.id, limits)?;
            check_stat("gpus.util_pct", &g.util_pct, n, Some((0.0, 100.0)))?;
            check_stat(
                "gpus.temperature_c",
                &g.temperature_c,
                n,
                Some((-50.0, 200.0)),
            )?;
            check_stat("gpus.power_w", &g.power_w, n, Some((0.0, 10_000.0)))?;
        }
        for d in &self.disks {
            check_id("disks.device", &d.device, limits)?;
            check_stat("disks.read_bps", &d.read_bps, n, Some((0.0, f64::MAX)))?;
            check_stat("disks.write_bps", &d.write_bps, n, Some((0.0, f64::MAX)))?;
        }
        for i in &self.networks {
            check_id("networks.interface", &i.interface, limits)?;
            check_stat("networks.rx_bps", &i.rx_bps, n, Some((0.0, f64::MAX)))?;
            check_stat("networks.tx_bps", &i.tx_bps, n, Some((0.0, f64::MAX)))?;
        }
        for f in &self.filesystems {
            if f.mount.is_empty() || f.mount.len() > 256 {
                return Err(ValidationError::BadId {
                    field: "filesystems.mount",
                });
            }
        }
        Ok(())
    }
}

fn check_len(field: &'static str, len: usize, max: usize) -> Result<(), ValidationError> {
    if len > max {
        Err(ValidationError::TooMany { field, len, max })
    } else {
        Ok(())
    }
}

fn check_id(field: &'static str, s: &str, limits: &Limits) -> Result<(), ValidationError> {
    if s.is_empty() || s.len() > limits.max_id_len || s.chars().any(char::is_control) {
        Err(ValidationError::BadId { field })
    } else {
        Ok(())
    }
}

fn check_value(
    field: &'static str,
    v: Option<f64>,
    range: Option<(f64, f64)>,
) -> Result<(), ValidationError> {
    match (v, range) {
        (Some(x), _) if !x.is_finite() => Err(ValidationError::OutOfRange { field }),
        (Some(x), Some((lo, hi))) if x < lo || x > hi => Err(ValidationError::OutOfRange { field }),
        _ => Ok(()),
    }
}

fn check_stat(
    field: &'static str,
    s: &Stat,
    sample_count: u16,
    range: Option<(f64, f64)>,
) -> Result<(), ValidationError> {
    if s.valid_count > sample_count {
        return Err(ValidationError::OutOfRange { field });
    }
    for v in s.values() {
        check_value(field, v, range)?;
    }
    if let (Some(min), Some(max)) = (s.min, s.max)
        && min > max
    {
        return Err(ValidationError::OutOfRange { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Telemetry {
        let start = DateTime::parse_from_rfc3339("2026-11-30T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        Telemetry {
            schema_version: SCHEMA_VERSION,
            batch_id: "b-1".into(),
            boot_id: "boot-1".into(),
            sequence: 42,
            window_start: start,
            window_end: start + chrono::Duration::seconds(60),
            sample_interval_sec: 5,
            sample_count: 12,
            host: HostMetrics {
                cpu_pct: Stat {
                    avg: Some(48.0),
                    min: Some(12.0),
                    max: Some(91.0),
                    latest: Some(40.0),
                    valid_count: 12,
                },
                ram_used_bytes: Some(8_589_934_592),
                ram_available_bytes: Some(8_589_934_592),
                ram_total_bytes: Some(17_179_869_184),
                swap_used_bytes: Some(0),
                swap_total_bytes: Some(0),
                load1: Some(0.5),
                load5: Some(0.4),
                load15: Some(0.3),
                uptime_sec: Some(3600),
                temperature_c: Stat::MISSING,
            },
            gpus: vec![GpuMetrics {
                id: "GPU-1".into(),
                vendor: GpuVendor::Nvidia,
                name: Some("RTX".into()),
                util_pct: Stat {
                    avg: Some(95.0),
                    min: Some(90.0),
                    max: Some(99.0),
                    latest: Some(95.0),
                    valid_count: 12,
                },
                vram_used_bytes: Some(2_147_483_648),
                vram_total_bytes: Some(8_589_934_592),
                temperature_c: Stat {
                    avg: Some(72.0),
                    min: Some(70.0),
                    max: Some(74.0),
                    latest: Some(72.0),
                    valid_count: 12,
                },
                power_w: Stat::MISSING,
            }],
            disks: vec![],
            networks: vec![],
            filesystems: vec![],
            missing: vec![Missing {
                metric: "gpu_power".into(),
                reason: "not_supported".into(),
            }],
        }
    }

    #[test]
    fn roundtrip_json_keeps_nulls() {
        let t = sample();
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"power_w\":{\"avg\":null"));
        let back: Telemetry = serde_json::from_str(&json).unwrap();
        assert_eq!(back, t);
        assert!(back.validate(&Limits::default()).is_ok());
    }

    #[test]
    fn missing_arrays_default_to_empty() {
        let mut v = serde_json::to_value(sample()).unwrap();
        let o = v.as_object_mut().unwrap();
        for k in ["gpus", "disks", "networks", "filesystems", "missing"] {
            o.remove(k);
        }
        v["host"].as_object_mut().unwrap().remove("temperature_c");
        let t: Telemetry = serde_json::from_value(v).unwrap();
        assert!(t.gpus.is_empty());
        assert_eq!(t.host.temperature_c, Stat::MISSING);
    }

    #[test]
    fn rejects_bad_values() {
        let l = Limits::default();
        let mut t = sample();
        t.schema_version = 2;
        assert_eq!(t.validate(&l), Err(ValidationError::SchemaVersion(2)));

        let mut t = sample();
        t.host.cpu_pct.max = Some(150.0);
        assert!(t.validate(&l).is_err());

        let mut t = sample();
        t.host.cpu_pct.avg = Some(f64::NAN);
        assert!(t.validate(&l).is_err());

        let mut t = sample();
        t.host.cpu_pct.valid_count = 13;
        assert!(t.validate(&l).is_err());

        let mut t = sample();
        t.window_end = t.window_start - chrono::Duration::seconds(1);
        assert_eq!(t.validate(&l), Err(ValidationError::WindowOrder));

        let mut t = sample();
        t.gpus = vec![t.gpus[0].clone(); 17];
        assert!(matches!(
            t.validate(&l),
            Err(ValidationError::TooMany { .. })
        ));

        let mut t = sample();
        t.batch_id = String::new();
        assert!(t.validate(&l).is_err());
    }
}
