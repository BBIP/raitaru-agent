//! Linux 수집 구현. 각 수집기는 따로 초기화하고, 하나가 실패해도 나머지는 계속 돈다.

use sysinfo::{Components, Disks, Networks, System};

use crate::gpu::Gpus;
use crate::{CollectError, DiskCounters, NetCounters, Sample, missing};
use crate::{host, parse};

pub struct Collector {
    sys: Result<System, String>,
    disks: Result<Disks, String>,
    nets: Result<Networks, String>,
    comps: Result<Components, String>,
    gpus: Gpus,
    cpu_primed: bool,
}

impl Collector {
    pub fn new() -> Result<Self, CollectError> {
        let e = |e: sysinfo::Error| e.to_string();
        Ok(Self {
            sys: System::new().map_err(e),
            disks: Disks::new_with_refreshed_list().map_err(e),
            nets: Networks::new_with_refreshed_list().map_err(e),
            comps: Components::new_with_refreshed_list().map_err(e),
            gpus: Gpus::new(),
            cpu_primed: false,
        })
    }

    pub fn sample(&mut self) -> Sample {
        let mut s = Sample::default();
        self.host(&mut s);
        self.gpus.sample(&mut s.gpus, &mut s.missing);
        disk_io(&mut s);
        self.network(&mut s);
        self.filesystems(&mut s);
        s
    }

    fn host(&mut self, s: &mut Sample) {
        let h = &mut s.host;
        match &mut self.sys {
            Ok(sys) => {
                sys.refresh_cpu_usage();
                sys.refresh_memory();
                if self.cpu_primed {
                    h.cpu_pct = Some(f64::from(sys.global_cpu_usage()).clamp(0.0, 100.0));
                } else {
                    // CPU 사용률은 두 번째 갱신부터 의미가 있다.
                    self.cpu_primed = true;
                    s.missing.push(missing("cpu", "first_sample"));
                }
                h.ram_used_bytes = Some(sys.used_memory());
                h.ram_available_bytes = Some(sys.available_memory());
                h.ram_total_bytes = Some(sys.total_memory());
                h.swap_used_bytes = Some(sys.used_swap());
                h.swap_total_bytes = Some(sys.total_swap());
            }
            Err(e) => s.missing.push(missing("cpu", format!("system_init: {e}"))),
        }
        match System::load_average() {
            Ok(l) => {
                h.load1 = Some(l.one);
                h.load5 = Some(l.five);
                h.load15 = Some(l.fifteen);
            }
            Err(e) => s.missing.push(missing("load", e.to_string())),
        }
        h.uptime_sec = System::uptime().ok();
        h.cpu_temp_c = self.cpu_temp(&mut s.missing);
    }

    fn cpu_temp(&mut self, miss: &mut Vec<crate::Missing>) -> Option<f64> {
        let comps = match &mut self.comps {
            Ok(c) => c,
            Err(e) => {
                miss.push(missing("temperature", format!("components_init: {e}")));
                return None;
            }
        };
        comps.refresh(true);
        if comps.is_empty() {
            miss.push(missing("temperature", "no_hwmon"));
            return None;
        }
        let t = comps
            .iter()
            .filter(|c| parse::is_cpu_sensor(c.label()))
            .filter_map(|c| c.temperature())
            .map(f64::from)
            .filter(|t| t.is_finite())
            .reduce(f64::max);
        if t.is_none() {
            miss.push(missing("temperature", "no_cpu_sensor"));
        }
        t
    }

    fn network(&mut self, s: &mut Sample) {
        let nets = match &mut self.nets {
            Ok(n) => n,
            Err(e) => {
                s.missing
                    .push(missing("net", format!("networks_init: {e}")));
                return;
            }
        };
        nets.refresh(true);
        let sys_net = host::path("/sys/class/net");
        for (name, n) in nets.iter() {
            let name = name.to_string_lossy();
            // lo, 인터페이스가 아닌 항목(bonding_masters 등), 트래픽이 한 번도 없던 터널 장치 제외
            if name == "lo"
                || !sys_net.join(name.as_ref()).is_dir()
                || n.total_received() + n.total_transmitted() == 0
            {
                continue;
            }
            let Some(interface) = parse::clean_id(&name) else {
                continue;
            };
            s.networks.push(NetCounters {
                // 물리 NIC에는 device 링크가 있다. 가상 NIC는 Agent 집계에서 뺀다.
                is_virtual: !sys_net.join(name.as_ref()).join("device").exists(),
                interface,
                rx_bytes: n.total_received(),
                tx_bytes: n.total_transmitted(),
            });
        }
        s.networks.sort_by(|a, b| a.interface.cmp(&b.interface));
    }

    fn filesystems(&mut self, s: &mut Sample) {
        let disks = match &mut self.disks {
            Ok(d) => d,
            Err(e) => {
                s.missing
                    .push(missing("filesystem", format!("disks_init: {e}")));
                return;
            }
        };
        disks.refresh(true);
        // 호스트 루트가 있으면 그 아래 마운트(`-v /:/host`의 하위 마운트)만 호스트 경로로 바꿔 쓴다.
        let root = host::root();
        s.filesystems = parse::select_filesystems(disks.iter().filter_map(|d| {
            let mount = match root {
                Some(r) => host::strip(r, d.mount_point())?,
                None => d.mount_point().display().to_string(),
            };
            Some((
                d.name().to_string_lossy().into_owned(),
                mount,
                d.file_system().to_string_lossy().into_owned(),
                d.total_space(),
                d.available_space(),
            ))
        }));
    }
}

/// 블록 장치별 누적 I/O. sysinfo는 장치 파일이 없는 환경에서 오류 없이 0을 내므로 diskstats를 직접 읽는다.
fn disk_io(s: &mut Sample) {
    let text = match std::fs::read_to_string(host::path("/proc/diskstats")) {
        Ok(t) => t,
        Err(e) => {
            s.missing
                .push(missing("disk_io", format!("diskstats: {e}")));
            return;
        }
    };
    let sys_block = host::path("/sys/block");
    s.disks = parse::diskstats(&text)
        .into_iter()
        // /sys/block에 있는 것만 전체 디스크다(파티션 제외).
        .filter(|(name, ..)| sys_block.join(name).exists() && !parse::is_ignored_block_device(name))
        .filter_map(|(name, read_bytes, write_bytes)| {
            Some(DiskCounters {
                device: parse::clean_id(&name)?,
                read_bytes,
                write_bytes,
            })
        })
        .collect();
}
