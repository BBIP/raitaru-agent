//! 5초 샘플을 전송 창 하나(`Telemetry`)로 모은다. 누적 카운터 차분과 시간 점프 처리도 여기서 한다.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use crate::aggregate::{RateMissing, Sequencer, StatAcc, counter_rate, is_time_jump};
use chrono::{DateTime, Utc};
use raitaru_collector::{FilesystemUsage, GpuVendor, Sample};
use raitaru_protocol::telemetry::{
    DiskMetrics, GpuMetrics, HostMetrics, Limits, Missing, NetMetrics, Stat,
};
use raitaru_protocol::{SCHEMA_VERSION, Telemetry};

/// 로컬 샘플 간격(5초).
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
/// 벽시계와 monotonic 차이가 이보다 크면 시간 점프로 본다.
const JUMP_TOLERANCE: Duration = Duration::from_secs(10);

/// 서버 검증 범위를 벗어난 값은 버리지 않고 결측으로 바꾼다(창 전체가 거부되지 않게).
fn in_range(v: Option<f64>, lo: f64, hi: f64) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x >= lo && *x <= hi)
}

#[derive(Default)]
struct GpuAcc {
    vendor: Option<GpuVendor>,
    name: Option<String>,
    util: StatAcc,
    temp: StatAcc,
    power: StatAcc,
    vram_used: Option<u64>,
    vram_total: Option<u64>,
}

#[derive(Default)]
struct NetAcc {
    is_virtual: bool,
    rx: StatAcc,
    tx: StatAcc,
}

struct Window {
    samples: u16,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    cpu: StatAcc,
    temp: StatAcc,
    host: HostMetrics,
    gpus: BTreeMap<String, GpuAcc>,
    disks: BTreeMap<String, (StatAcc, StatAcc)>,
    nets: BTreeMap<String, NetAcc>,
    filesystems: Vec<FilesystemUsage>,
    missing: BTreeSet<(String, String)>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            samples: 0,
            start: None,
            end: None,
            cpu: StatAcc::default(),
            temp: StatAcc::default(),
            host: HostMetrics {
                cpu_pct: Stat::MISSING,
                ram_used_bytes: None,
                ram_available_bytes: None,
                ram_total_bytes: None,
                swap_used_bytes: None,
                swap_total_bytes: None,
                load1: None,
                load5: None,
                load15: None,
                uptime_sec: None,
                temperature_c: Stat::MISSING,
            },
            gpus: BTreeMap::new(),
            disks: BTreeMap::new(),
            nets: BTreeMap::new(),
            filesystems: vec![],
            missing: BTreeSet::new(),
        }
    }
}

pub struct Aggregator {
    boot_id: String,
    seq: Sequencer,
    limits: Limits,
    prev_at: Option<(Duration, DateTime<Utc>)>,
    prev_disk: HashMap<String, (u64, u64)>,
    prev_net: HashMap<String, (u64, u64)>,
    win: Window,
}

impl Aggregator {
    pub fn new(boot_id: String) -> Self {
        Self {
            boot_id,
            seq: Sequencer::default(),
            limits: Limits::default(),
            prev_at: None,
            prev_disk: HashMap::new(),
            prev_net: HashMap::new(),
            win: Window::default(),
        }
    }

    /// 지금 창의 샘플 수.
    pub fn samples(&self) -> u16 {
        self.win.samples
    }

    /// 샘플 하나를 더한다. `mono`는 Agent 시작 후 monotonic 경과, `wall`은 수집 시각.
    /// 시간 점프가 있으면 이전 창을 먼저 닫아 돌려준다.
    pub fn push(
        &mut self,
        s: Sample,
        mono: Duration,
        wall: DateTime<Utc>,
        uptime_ms: Option<u64>,
    ) -> Option<Telemetry> {
        let (dt, jump) = match self.prev_at {
            Some((pm, pw)) => {
                let dt = mono.saturating_sub(pm);
                let wall_ms = (wall - pw).num_milliseconds();
                (dt, is_time_jump(dt, wall_ms, JUMP_TOLERANCE))
            }
            None => (Duration::ZERO, false),
        };
        self.prev_at = Some((mono, wall));
        let closed = if jump { self.close(uptime_ms) } else { None };
        let w = &mut self.win;

        w.samples += 1;
        w.start.get_or_insert(wall);
        w.end = Some(wall);

        // 호스트
        let h = &s.host;
        w.cpu.push(in_range(h.cpu_pct, 0.0, 100.0));
        w.temp.push(in_range(h.cpu_temp_c, -50.0, 200.0));
        let wh = &mut w.host;
        wh.ram_used_bytes = h.ram_used_bytes.or(wh.ram_used_bytes);
        wh.ram_available_bytes = h.ram_available_bytes.or(wh.ram_available_bytes);
        wh.ram_total_bytes = h.ram_total_bytes.or(wh.ram_total_bytes);
        wh.swap_used_bytes = h.swap_used_bytes.or(wh.swap_used_bytes);
        wh.swap_total_bytes = h.swap_total_bytes.or(wh.swap_total_bytes);
        wh.load1 = in_range(h.load1, 0.0, 1.0e6).or(wh.load1);
        wh.load5 = in_range(h.load5, 0.0, 1.0e6).or(wh.load5);
        wh.load15 = in_range(h.load15, 0.0, 1.0e6).or(wh.load15);
        wh.uptime_sec = h.uptime_sec.or(wh.uptime_sec);

        // GPU
        for g in s.gpus {
            let a = w.gpus.entry(g.id).or_default();
            a.vendor = Some(g.vendor);
            a.name = g.name.or(a.name.take());
            a.util.push(in_range(g.util_pct, 0.0, 100.0));
            a.temp.push(in_range(g.temperature_c, -50.0, 200.0));
            a.power.push(in_range(g.power_w, 0.0, 10_000.0));
            a.vram_used = g.vram_used_bytes.or(a.vram_used);
            a.vram_total = g.vram_total_bytes.or(a.vram_total);
        }

        // 누적 카운터 → rate
        let mut rate_missing: Vec<(String, RateMissing)> = vec![];
        let mut rate = |key: String, prev: Option<u64>, cur: u64| -> Option<f64> {
            let r = if jump {
                Err(RateMissing::TimeJump)
            } else {
                counter_rate(prev, cur, dt)
            };
            r.map_err(|m| rate_missing.push((key, m))).ok()
        };
        let mut next_disk = HashMap::new();
        for d in s.disks {
            let p = self.prev_disk.get(&d.device).copied();
            let rd = rate(
                format!("disk_io:{}", d.device),
                p.map(|x| x.0),
                d.read_bytes,
            );
            let wr = rate(
                format!("disk_io:{}", d.device),
                p.map(|x| x.1),
                d.write_bytes,
            );
            let e = w.disks.entry(d.device.clone()).or_default();
            e.0.push(rd);
            e.1.push(wr);
            next_disk.insert(d.device, (d.read_bytes, d.write_bytes));
        }
        let mut next_net = HashMap::new();
        // 가상 NIC(veth·브리지·터널·VPN 등)는 보내지 않는다.
        // 컨테이너가 많은 호스트에서 행 수가 몇 배로 늘고 재시작마다 이름이 바뀌기 때문이다.
        // 물리 NIC가 하나도 없으면(LXC·OpenVZ 안처럼 eth0이 veth인 경우) 가상 NIC를 그대로 보낸다.
        let has_physical = s.networks.iter().any(|n| !n.is_virtual);
        for n in s.networks {
            if has_physical && n.is_virtual {
                continue;
            }
            let p = self.prev_net.get(&n.interface).copied();
            let rx = rate(format!("net:{}", n.interface), p.map(|x| x.0), n.rx_bytes);
            let tx = rate(format!("net:{}", n.interface), p.map(|x| x.1), n.tx_bytes);
            let e = w.nets.entry(n.interface.clone()).or_default();
            e.is_virtual = n.is_virtual;
            e.rx.push(rx);
            e.tx.push(tx);
            next_net.insert(n.interface, (n.rx_bytes, n.tx_bytes));
        }
        // 사라진 장치는 잊는다(다시 나타나면 first_sample).
        self.prev_disk = next_disk;
        self.prev_net = next_net;

        for (k, m) in rate_missing {
            w.missing.insert((k, m.as_str().to_owned()));
        }
        for m in s.missing {
            w.missing.insert((m.metric, m.reason));
        }
        if !s.filesystems.is_empty() {
            w.filesystems = s.filesystems;
        }
        closed
    }

    /// 지금 창을 닫아 `Telemetry`로 만든다. 샘플이 없으면 `None`.
    pub fn close(&mut self, uptime_ms: Option<u64>) -> Option<Telemetry> {
        let w = std::mem::take(&mut self.win);
        let (Some(start), Some(end)) = (w.start, w.end) else {
            return None;
        };
        let l = self.limits;
        let sequence = self.seq.next(uptime_ms);
        let mut missing: Vec<Missing> = w
            .missing
            .into_iter()
            .map(|(metric, reason)| Missing { metric, reason })
            .collect();
        if missing.len() > l.max_missing {
            missing.truncate(l.max_missing - 1);
            missing.push(Missing {
                metric: "missing".into(),
                reason: "truncated".into(),
            });
        }
        let mut host = w.host;
        host.cpu_pct = w.cpu.finish();
        host.temperature_c = w.temp.finish();
        Some(Telemetry {
            schema_version: SCHEMA_VERSION,
            batch_id: format!("{}-{sequence}", self.boot_id),
            boot_id: self.boot_id.clone(),
            sequence,
            window_start: start,
            window_end: end.max(start),
            sample_interval_sec: SAMPLE_INTERVAL.as_secs() as u16,
            sample_count: w.samples,
            host,
            gpus: w
                .gpus
                .into_iter()
                .filter_map(|(id, a)| {
                    Some(GpuMetrics {
                        vendor: a.vendor?,
                        id,
                        name: a.name,
                        util_pct: a.util.finish(),
                        vram_used_bytes: a.vram_used,
                        vram_total_bytes: a.vram_total,
                        temperature_c: a.temp.finish(),
                        power_w: a.power.finish(),
                    })
                })
                .take(l.max_gpus)
                .collect(),
            disks: w
                .disks
                .into_iter()
                .map(|(device, (r, wr))| DiskMetrics {
                    device,
                    read_bps: r.finish(),
                    write_bps: wr.finish(),
                })
                .take(l.max_disks)
                .collect(),
            networks: w
                .nets
                .into_iter()
                .map(|(interface, a)| NetMetrics {
                    interface,
                    is_virtual: a.is_virtual,
                    rx_bps: a.rx.finish(),
                    tx_bps: a.tx.finish(),
                })
                .take(l.max_networks)
                .collect(),
            filesystems: w.filesystems.into_iter().take(l.max_filesystems).collect(),
            missing,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use raitaru_collector::{DiskCounters, GpuSample, HostSample, NetCounters};

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sample(disk_bytes: u64, cpu: Option<f64>) -> Sample {
        Sample {
            host: HostSample {
                cpu_pct: cpu,
                ram_used_bytes: Some(1),
                ram_total_bytes: Some(2),
                ..Default::default()
            },
            disks: vec![DiskCounters {
                device: "vda".into(),
                read_bytes: disk_bytes,
                write_bytes: 0,
            }],
            networks: vec![NetCounters {
                interface: "eth0".into(),
                is_virtual: false,
                rx_bytes: disk_bytes,
                tx_bytes: 0,
            }],
            ..Default::default()
        }
    }

    fn at(i: u64) -> (Duration, DateTime<Utc>) {
        (
            Duration::from_secs(5 * i),
            t0() + chrono::Duration::seconds(5 * i as i64),
        )
    }

    fn has_missing(t: &Telemetry, metric: &str, reason: &str) -> bool {
        t.missing
            .iter()
            .any(|m| m.metric == metric && m.reason == reason)
    }

    #[test]
    fn first_sample_rate_is_missing_then_rates_follow() {
        let mut a = Aggregator::new("boot".into());
        for (i, bytes) in [0u64, 5_000, 10_000].into_iter().enumerate() {
            let (m, w) = at(i as u64);
            assert!(
                a.push(sample(bytes, Some(10.0)), m, w, Some(1000))
                    .is_none()
            );
        }
        let t = a.close(Some(1000)).unwrap();
        t.validate(&Limits::default()).unwrap();
        assert_eq!(t.sample_count, 3);
        let d = &t.disks[0].read_bps;
        assert_eq!(d.valid_count, 2);
        assert_eq!(d.avg, Some(1000.0));
        assert!(has_missing(&t, "disk_io:vda", "first_sample"));
        assert_eq!(t.batch_id, format!("boot-{}", t.sequence));
        assert_eq!(t.window_end - t.window_start, chrono::Duration::seconds(10));
    }

    #[test]
    fn counter_reset_is_missing_not_negative() {
        let mut a = Aggregator::new("boot".into());
        for (i, bytes) in [10_000u64, 15_000, 100].into_iter().enumerate() {
            let (m, w) = at(i as u64);
            a.push(sample(bytes, None), m, w, None);
        }
        let t = a.close(None).unwrap();
        let d = &t.disks[0].read_bps;
        assert_eq!(d.valid_count, 1);
        assert_eq!(d.min, Some(1000.0));
        assert!(has_missing(&t, "disk_io:vda", "counter_reset"));
        assert!(has_missing(&t, "net:eth0", "counter_reset"));
        // CPU 값이 하나도 없으면 0이 아니라 null.
        assert_eq!(t.host.cpu_pct, Stat::MISSING);
        t.validate(&Limits::default()).unwrap();
    }

    #[test]
    fn suspend_time_jump_closes_window_and_skips_rate() {
        let mut a = Aggregator::new("boot".into());
        let (m0, w0) = at(0);
        let (m1, w1) = at(1);
        a.push(sample(0, Some(1.0)), m0, w0, Some(1_000));
        a.push(sample(5_000, Some(1.0)), m1, w1, Some(1_000));
        // suspend 1시간 후: monotonic은 5초만, 벽시계는 1시간 흘렀다.
        let w2 = w1 + chrono::Duration::hours(1);
        let closed = a
            .push(
                sample(9_000, Some(1.0)),
                m1 + SAMPLE_INTERVAL,
                w2,
                Some(3_700_000),
            )
            .expect("점프 전 창이 닫혀야 함");
        assert_eq!(closed.sample_count, 2);
        assert_eq!(closed.window_end, w1);
        let next = a.close(Some(3_705_000)).unwrap();
        assert_eq!(next.sample_count, 1);
        assert_eq!(next.window_start, w2);
        assert!(next.sequence > closed.sequence);
        assert_eq!(next.disks[0].read_bps.valid_count, 0);
        assert!(has_missing(&next, "disk_io:vda", "time_jump"));
        next.validate(&Limits::default()).unwrap();
    }

    #[test]
    fn clock_step_backwards_never_inverts_window() {
        let mut a = Aggregator::new("boot".into());
        let (m0, w0) = at(0);
        a.push(sample(0, None), m0, w0, None);
        let back = w0 - chrono::Duration::minutes(10);
        let closed = a
            .push(sample(1, None), SAMPLE_INTERVAL, back, None)
            .unwrap();
        closed.validate(&Limits::default()).unwrap();
        a.close(None).unwrap().validate(&Limits::default()).unwrap();
    }

    fn net(name: &str, is_virtual: bool) -> NetCounters {
        NetCounters {
            interface: name.into(),
            is_virtual,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }

    fn net_names(networks: Vec<NetCounters>) -> Vec<String> {
        let mut a = Aggregator::new("boot".into());
        let mut s = sample(0, None);
        s.networks = networks;
        let (m, w) = at(0);
        a.push(s, m, w, None);
        let t = a.close(None).unwrap();
        t.networks.into_iter().map(|n| n.interface).collect()
    }

    #[test]
    fn virtual_nics_dropped_when_physical_exists() {
        let names = net_names(vec![
            net("br-1a2b", true),
            net("docker0", true),
            net("eth0", false),
            net("veth9f", true),
        ]);
        assert_eq!(names, ["eth0"]);
    }

    #[test]
    fn virtual_nics_kept_when_no_physical() {
        // LXC 컨테이너 안: eth0 자체가 veth라 device 링크가 없다.
        let names = net_names(vec![net("eth0", true), net("wg0", true)]);
        assert_eq!(names, ["eth0", "wg0"]);
    }

    #[test]
    fn device_vanishing_and_returning_is_first_sample() {
        let mut a = Aggregator::new("boot".into());
        let (m0, w0) = at(0);
        let (m1, w1) = at(1);
        let (m2, w2) = at(2);
        a.push(sample(0, None), m0, w0, None);
        let mut gone = sample(0, None);
        gone.disks.clear();
        a.push(gone, m1, w1, None);
        a.push(sample(10_000, None), m2, w2, None);
        let t = a.close(None).unwrap();
        assert_eq!(t.disks[0].read_bps.valid_count, 0);
    }

    #[test]
    fn out_of_range_values_become_missing_and_gpu_kept() {
        let mut a = Aggregator::new("boot".into());
        let mut s = sample(0, Some(250.0));
        s.host.cpu_temp_c = Some(f64::NAN);
        s.gpus.push(GpuSample {
            id: "GPU-1".into(),
            vendor: GpuVendor::Nvidia,
            name: Some("Test".into()),
            util_pct: Some(50.0),
            vram_used_bytes: Some(1),
            vram_total_bytes: Some(2),
            temperature_c: Some(60.0),
            power_w: None,
        });
        let (m, w) = at(0);
        a.push(s, m, w, None);
        let t = a.close(None).unwrap();
        t.validate(&Limits::default()).unwrap();
        assert_eq!(t.host.cpu_pct.valid_count, 0);
        assert_eq!(t.gpus[0].util_pct.avg, Some(50.0));
        assert_eq!(t.gpus[0].power_w, Stat::MISSING);
    }

    #[test]
    fn missing_list_is_capped() {
        let mut a = Aggregator::new("boot".into());
        let mut s = sample(0, None);
        for i in 0..100 {
            s.missing.push(Missing {
                metric: format!("m{i:03}"),
                reason: "x".into(),
            });
        }
        let (m, w) = at(0);
        a.push(s, m, w, None);
        let t = a.close(None).unwrap();
        assert_eq!(t.missing.len(), Limits::default().max_missing);
        t.validate(&Limits::default()).unwrap();
    }

    #[test]
    fn empty_window_is_none() {
        assert!(Aggregator::new("b".into()).close(None).is_none());
    }
}
