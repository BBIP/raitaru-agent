//! GPU 수집. NVIDIA는 NVML(`libnvidia-ml.so.1`을 런타임에 불러옴), AMD는 amdgpu sysfs(실험적: 실제 장비에서 아직 확인하지 않음).
//! 드라이버·라이브러리가 없으면 Agent를 멈추지 않고 `missing`으로 남긴다.

use std::fs;
use std::path::{Path, PathBuf};

use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::error::NvmlError;

use crate::parse::clean_id;
use crate::{GpuSample, GpuVendor, Missing, missing};

/// NVML 초기화 실패 후 다시 시도할 샘플 수(5초 × 60 = 5분). 부팅 직후 드라이버가 늦게 올라오는 경우를 위함.
const NVML_RETRY_SAMPLES: u32 = 60;

pub struct Gpus {
    nvml: Result<Nvml, String>,
    since_init: u32,
}

impl Gpus {
    pub fn new() -> Self {
        Self {
            nvml: init_nvml(),
            since_init: 0,
        }
    }

    pub fn sample(&mut self, out: &mut Vec<GpuSample>, miss: &mut Vec<Missing>) {
        if self.nvml.is_err() {
            self.since_init += 1;
            if self.since_init >= NVML_RETRY_SAMPLES {
                self.since_init = 0;
                self.nvml = init_nvml();
            }
        }
        match &self.nvml {
            Ok(n) => sample_nvidia(n, out, miss),
            Err(reason) => miss.push(missing("gpu_nvidia", reason.clone())),
        }
        sample_amd(&crate::host::path("/sys/class/drm"), out, miss);
    }
}

fn init_nvml() -> Result<Nvml, String> {
    Nvml::init().map_err(|e| match e {
        NvmlError::LibloadingError(_) | NvmlError::LibraryNotFound => "nvml_not_found".into(),
        NvmlError::DriverNotLoaded => "driver_not_loaded".into(),
        NvmlError::NoPermission => "no_permission".into(),
        other => format!("nvml_init: {other}"),
    })
}

fn reason(e: &NvmlError) -> String {
    match e {
        NvmlError::NotSupported => "not_supported".into(),
        NvmlError::NoPermission => "no_permission".into(),
        NvmlError::GpuLost => "gpu_lost".into(),
        other => format!("nvml: {other}"),
    }
}

fn sample_nvidia(nvml: &Nvml, out: &mut Vec<GpuSample>, miss: &mut Vec<Missing>) {
    let count = match nvml.device_count() {
        Ok(c) => c,
        Err(e) => {
            miss.push(missing("gpu_nvidia", reason(&e)));
            return;
        }
    };
    for i in 0..count {
        let d = match nvml.device_by_index(i) {
            Ok(d) => d,
            Err(e) => {
                miss.push(missing(format!("gpu_nvidia:{i}"), reason(&e)));
                continue;
            }
        };
        // 식별자는 UUID만 쓴다(PCI 주소·인덱스는 재부팅·슬롯 변경에 바뀜). UUID가 없으면 이 장치를 건너뛴다.
        let Some(id) = d.uuid().ok().and_then(|u| clean_id(&u)) else {
            miss.push(missing(format!("gpu_nvidia:{i}"), "no_uuid"));
            continue;
        };
        let mut field = |name: &str, r: Result<f64, NvmlError>| match r {
            Ok(v) => Some(v),
            Err(e) => {
                miss.push(missing(format!("gpu_{name}:{id}"), reason(&e)));
                None
            }
        };
        let util = field("util", d.utilization_rates().map(|u| f64::from(u.gpu)));
        let temp = field("temp", d.temperature(TemperatureSensor::Gpu).map(f64::from));
        let power = field("power", d.power_usage().map(|mw| f64::from(mw) / 1000.0));
        let mem = d.memory_info();
        if let Err(e) = &mem {
            miss.push(missing(format!("gpu_vram:{id}"), reason(e)));
        }
        out.push(GpuSample {
            name: d.name().ok(),
            vendor: GpuVendor::Nvidia,
            util_pct: util,
            vram_used_bytes: mem.as_ref().ok().map(|m| m.used),
            vram_total_bytes: mem.as_ref().ok().map(|m| m.total),
            temperature_c: temp,
            power_w: power,
            id,
        });
    }
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_owned())
}

fn read_num(p: &Path) -> Option<f64> {
    read_trim(p)?.parse().ok()
}

/// AMD GPU: amdgpu 드라이버의 sysfs(vendor 0x1002). 실제 장비에서 아직 확인하지 않았다.
fn sample_amd(drm: &Path, out: &mut Vec<GpuSample>, miss: &mut Vec<Missing>) {
    let Ok(entries) = fs::read_dir(drm) else {
        return;
    };
    let mut devs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("card") && !n.contains('-') // card0-HDMI-A-1 같은 커넥터 제외
        })
        .map(|e| e.path().join("device"))
        .filter(|dev| read_trim(&dev.join("vendor")).is_some_and(|v| v == "0x1002"))
        .collect();
    devs.sort();
    for dev in devs {
        let pci = fs::canonicalize(&dev)
            .ok()
            .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
        let id = read_trim(&dev.join("unique_id"))
            .and_then(|u| clean_id(&u))
            .or_else(|| pci.and_then(|p| clean_id(&format!("pci-{p}"))));
        let Some(id) = id else {
            miss.push(missing("gpu_amd", "no_id"));
            continue;
        };
        let hwmon = fs::read_dir(dev.join("hwmon"))
            .ok()
            .and_then(|mut d| d.next())
            .and_then(|e| e.ok())
            .map(|e| e.path());
        let hw = |f: &str, scale: f64| {
            hwmon
                .as_ref()
                .and_then(|h| read_num(&h.join(f)))
                .map(|v| v / scale)
        };
        let temp = hw("temp1_input", 1000.0);
        let power = hw("power1_average", 1_000_000.0).or_else(|| hw("power1_input", 1_000_000.0));
        if temp.is_none() {
            miss.push(missing(format!("gpu_temp:{id}"), "no_hwmon"));
        }
        if power.is_none() {
            miss.push(missing(format!("gpu_power:{id}"), "no_hwmon"));
        }
        out.push(GpuSample {
            vendor: GpuVendor::Amd,
            name: read_trim(&dev.join("product_name")),
            util_pct: read_num(&dev.join("gpu_busy_percent")),
            vram_used_bytes: read_num(&dev.join("mem_info_vram_used")).map(|v| v as u64),
            vram_total_bytes: read_num(&dev.join("mem_info_vram_total")).map(|v| v as u64),
            temperature_c: temp,
            power_w: power,
            id,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 가짜 sysfs 트리로 AMD 경로를 확인한다(실제 장비 확인은 아님).
    #[test]
    fn amd_sysfs_fake_tree() {
        let root = std::env::temp_dir().join(format!("raitaru-drm-{}", std::process::id()));
        let dev = root.join("card0/device");
        let hw = dev.join("hwmon/hwmon3");
        fs::create_dir_all(&hw).unwrap();
        fs::create_dir_all(root.join("card0-HDMI-A-1")).unwrap();
        fs::write(dev.join("vendor"), "0x1002\n").unwrap();
        fs::write(dev.join("unique_id"), "abcdef0123\n").unwrap();
        fs::write(dev.join("gpu_busy_percent"), "37\n").unwrap();
        fs::write(dev.join("mem_info_vram_used"), "1024\n").unwrap();
        fs::write(dev.join("mem_info_vram_total"), "4096\n").unwrap();
        fs::write(hw.join("temp1_input"), "55000\n").unwrap();
        fs::write(hw.join("power1_average"), "120000000\n").unwrap();

        let (mut out, mut miss) = (vec![], vec![]);
        sample_amd(&root, &mut out, &mut miss);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(out.len(), 1);
        let g = &out[0];
        assert_eq!(g.id, "abcdef0123");
        assert_eq!(g.util_pct, Some(37.0));
        assert_eq!(g.vram_total_bytes, Some(4096));
        assert_eq!(g.temperature_c, Some(55.0));
        assert_eq!(g.power_w, Some(120.0));
        assert!(miss.is_empty());
    }
}
