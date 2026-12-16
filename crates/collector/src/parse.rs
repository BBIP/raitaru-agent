//! 운영체제와 무관한 파싱·선택 규칙. macOS에서도 단위 테스트가 돈다.

use std::collections::HashMap;

use crate::FilesystemUsage;

/// `/proc/uptime` 첫 값(초).
pub fn uptime_secs(s: &str) -> Option<f64> {
    s.split_whitespace().next()?.parse().ok()
}

/// `/proc/self/status`의 `VmRSS:` (KiB).
pub fn vm_rss_kb(s: &str) -> Option<u64> {
    s.lines()
        .find(|l| l.starts_with("VmRSS:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// `/proc/self/stat`의 utime + stime(clock tick). comm에 공백·괄호가 있을 수 있어 마지막 `)` 뒤부터 센다.
pub fn cpu_ticks(s: &str) -> Option<u64> {
    let rest = s.rsplit_once(')')?.1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

/// `/proc/diskstats` 전체 → (장치명, 읽은 바이트, 쓴 바이트). 섹터는 커널 규약상 항상 512바이트.
pub fn diskstats(s: &str) -> Vec<(String, u64, u64)> {
    s.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let rd: u64 = f.get(5)?.parse().ok()?;
            let wr: u64 = f.get(9)?.parse().ok()?;
            Some((
                (*f.get(2)?).to_owned(),
                rd.saturating_mul(512),
                wr.saturating_mul(512),
            ))
        })
        .collect()
}

/// 디스크 I/O에서 뺄 가상 블록 장치.
pub fn is_ignored_block_device(name: &str) -> bool {
    ["loop", "ram", "nbd", "zram", "sr", "fd"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// hwmon 센서 라벨이 CPU 패키지·다이 온도인지. sysinfo 라벨은 `<칩> <센서>` 모양이다.
pub fn is_cpu_sensor(label: &str) -> bool {
    let l = label.to_ascii_lowercase();
    [
        "coretemp",
        "k10temp",
        "zenpower",
        "package id",
        "tctl",
        "tdie",
        "cpu",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// 용량에서 뺄 파일시스템(가상·읽기 전용 이미지).
pub fn is_ignored_filesystem(fs: &str) -> bool {
    matches!(
        fs,
        "overlay" | "squashfs" | "tmpfs" | "devtmpfs" | "ramfs" | "iso9660" | "nsfs"
    )
}

/// 용량에서 뺄 마운트 경로. sysinfo가 `/proc/mounts`에 적용하는 규칙과 같다. 호스트 루트(`/host`) 아래
/// 마운트는 앞부분을 떼어 낸 뒤에야 이 규칙에 걸리므로 여기서 다시 적용한다.
pub fn is_ignored_mount(mount: &str) -> bool {
    let under = |p: &str| mount == p || mount.starts_with(&format!("{p}/"));
    under("/sys") || under("/proc") || (under("/run") && !under("/run/media"))
}

/// 마운트 목록(장치, 마운트 경로, fs, 전체, 사용 가능) → 장치마다 경로가 가장 짧은 마운트 하나.
/// 같은 장치의 bind mount를 하나로 합친다. 결과는 마운트 경로 순.
pub fn select_filesystems(
    mounts: impl IntoIterator<Item = (String, String, String, u64, u64)>,
) -> Vec<FilesystemUsage> {
    let mut by_device: HashMap<String, (String, u64, u64)> = HashMap::new();
    for (dev, mount, fs, total, avail) in mounts {
        if is_ignored_filesystem(&fs)
            || is_ignored_mount(&mount)
            || total == 0
            || mount.is_empty()
            || mount.len() > 256
        {
            continue;
        }
        let shorter = by_device
            .get(&dev)
            .is_none_or(|(m, ..)| (mount.len(), &mount) < (m.len(), m));
        if shorter {
            by_device.insert(dev, (mount, total, avail));
        }
    }
    let mut v: Vec<FilesystemUsage> = by_device
        .into_values()
        .map(|(mount, total_bytes, available_bytes)| FilesystemUsage {
            mount,
            total_bytes,
            available_bytes,
        })
        .collect();
    v.sort_by(|a, b| a.mount.cmp(&b.mount));
    v
}

/// telemetry ID 한도(64바이트, 제어 문자 금지)에 맞춘다. 빈 문자열이면 `None`.
pub fn clean_id(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.trim().chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > 64 {
            break;
        }
        out.push(c);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diskstats_lines_parse_sectors_as_bytes() {
        let s = " 254       0 vda 27092 4264 813506 21622 411611 633203 46520704 1420369 0 96587\n\
                 7 0 loop0 1 2 3\n";
        assert_eq!(
            diskstats(s),
            vec![("vda".into(), 813_506 * 512, 46_520_704 * 512)]
        );
    }

    #[test]
    fn proc_self_parsers() {
        assert_eq!(uptime_secs("12345.67 999.00\n"), Some(12345.67));
        assert_eq!(vm_rss_kb("Name:\tx\nVmRSS:\t  2400 kB\n"), Some(2400));
        let stat = "123 (raitaru agent) S 1 123 123 0 -1 4194560 1 0 0 0 7 3 0 0";
        assert_eq!(cpu_ticks(stat), Some(10));
    }

    #[test]
    fn ignores_virtual_block_devices() {
        assert!(is_ignored_block_device("loop3"));
        assert!(is_ignored_block_device("zram0"));
        assert!(!is_ignored_block_device("nvme0n1"));
        assert!(!is_ignored_block_device("dm-0"));
    }

    #[test]
    fn cpu_sensor_labels() {
        assert!(is_cpu_sensor("coretemp Package id 0"));
        assert!(is_cpu_sensor("k10temp Tctl"));
        assert!(!is_cpu_sensor("nvme Composite"));
        assert!(!is_cpu_sensor("acpitz temp1"));
    }

    #[test]
    fn filesystems_merge_bind_mounts_and_skip_virtual() {
        let m = |d: &str, p: &str, fs: &str| (d.into(), p.into(), fs.into(), 100, 40);
        let v = select_filesystems([
            m("/dev/vda1", "/etc/hosts", "ext4"),
            m("/dev/vda1", "/", "ext4"),
            m("/dev/vdb", "/data", "xfs"),
            m("overlay", "/", "overlay"),
            m("tmpfs", "/run", "tmpfs"),
            m("ROSETTA", "/run/rosetta", "virtiofs"),
            m("/dev/sdb1", "/run/media/usb", "ext4"),
        ]);
        let mounts: Vec<_> = v.iter().map(|f| f.mount.as_str()).collect();
        assert_eq!(mounts, ["/", "/data", "/run/media/usb"]);
    }

    #[test]
    fn clean_id_limits_length_and_controls() {
        assert_eq!(clean_id(" GPU-1\n"), Some("GPU-1".into()));
        assert_eq!(clean_id(&"a".repeat(100)).unwrap().len(), 64);
        assert_eq!(clean_id("\t"), None);
    }
}
