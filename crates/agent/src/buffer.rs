//! 전송하지 못한 batch를 담는 제한 크기 FIFO 버퍼(JSON Lines 파일).
//!
//! - 들어온 순서대로 보낸다(재전송은 오래된 것부터).
//! - 한도(개수·바이트)를 넘으면 가장 오래된 것부터 버린다. 최신 상태가 더 중요하다.
//! - 파일은 Agent 재시작 뒤에도 남아 이어서 보낸다. 읽기·쓰기 실패 시 메모리로만 계속한다.
//! - 파일은 뒤에 덧붙이기만 하고, 앞쪽의 보냈거나 버린 줄은 [`COMPACT_EVERY`]개가 쌓이면 한 번에 정리한다.
//! - 같은 batch가 두 번 나갈 수 있다(파일 정리 전 종료 등). 서버가 batch_id·기본 키로 중복을 막는다.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// 파일 앞쪽에 보냈거나 버린 줄이 이만큼 쌓이면 파일을 다시 쓴다(매번 다시 쓰지 않기 위함).
const COMPACT_EVERY: usize = 32;

pub struct Buffer {
    q: VecDeque<String>,
    bytes: usize,
    max_batches: usize,
    max_bytes: usize,
    path: Option<PathBuf>,
    /// 파일 앞쪽에 남은, 이미 보냈거나 버린 줄 수.
    stale_in_file: usize,
    dropped: u64,
}

impl Buffer {
    pub fn memory(max_batches: usize, max_bytes: usize) -> Self {
        Self {
            q: VecDeque::new(),
            bytes: 0,
            max_batches: max_batches.max(1),
            max_bytes: max_bytes.max(1),
            path: None,
            stale_in_file: 0,
            dropped: 0,
        }
    }

    /// 파일 버퍼를 연다. 남아 있던 줄을 읽어 이어서 보낸다.
    /// 파일을 읽을 수 없으면(권한, 깨진 내용 등) 파일은 그대로 두고 메모리로만 동작한다.
    pub fn open(path: PathBuf, max_batches: usize, max_bytes: usize) -> Self {
        let mut b = Self::memory(max_batches, max_bytes);
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                for line in text.lines().filter(|l| l.starts_with('{')) {
                    b.push_mem(line.to_owned());
                }
                if !b.q.is_empty() {
                    tracing::info!(batches = b.q.len(), path = %path.display(), "이전 미전송 batch를 불러옴");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "버퍼 파일을 읽지 못함. 파일은 그대로 두고 메모리로만 계속");
                return b;
            }
        }
        b.path = Some(path);
        b.compact();
        b
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 한도 때문에 버린 batch 수(누적).
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn front(&self) -> Option<&str> {
        self.q.front().map(String::as_str)
    }

    /// 한 줄(JSON, 개행 없음)을 뒤에 넣는다.
    pub fn push(&mut self, line: String) {
        debug_assert!(!line.contains('\n'));
        let evicted = self.push_mem(line);
        if let (Some(p), Some(l)) = (&self.path, self.q.back())
            && let Err(e) = append(p, l)
        {
            tracing::warn!(error = %e, "버퍼 파일 쓰기 실패(메모리로 계속)");
        }
        self.mark_stale(evicted);
    }

    pub fn pop_front(&mut self) {
        if let Some(l) = self.q.pop_front() {
            self.bytes -= l.len() + 1;
            self.mark_stale(1);
        }
    }

    /// 파일 앞쪽의 정리할 줄을 지금 정리한다(종료할 때).
    pub fn flush(&mut self) {
        if self.stale_in_file > 0 {
            self.compact();
        }
    }

    fn mark_stale(&mut self, n: usize) {
        self.stale_in_file += n;
        if self.stale_in_file > 0 && (self.q.is_empty() || self.stale_in_file >= COMPACT_EVERY) {
            self.compact();
        }
    }

    /// 메모리에 넣고 한도를 맞춘다. 버린 개수를 돌려준다.
    fn push_mem(&mut self, line: String) -> usize {
        self.bytes += line.len() + 1;
        self.q.push_back(line);
        let mut evicted = 0;
        while self.q.len() > 1 && (self.q.len() > self.max_batches || self.bytes > self.max_bytes) {
            if let Some(old) = self.q.pop_front() {
                self.bytes -= old.len() + 1;
                self.dropped += 1;
                evicted += 1;
            }
        }
        if evicted > 0 {
            tracing::warn!(
                dropped_total = self.dropped,
                "버퍼 한도 초과: 가장 오래된 batch를 버림"
            );
        }
        evicted
    }

    /// 파일을 지금 메모리 내용으로 다시 쓴다(임시 파일 → rename).
    fn compact(&mut self) {
        self.stale_in_file = 0;
        let Some(p) = &self.path else { return };
        let r = (|| -> std::io::Result<()> {
            if self.q.is_empty() {
                return match fs::remove_file(p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                };
            }
            let tmp = p.with_extension("jsonl.tmp");
            let mut f = create_private(&tmp, true)?;
            for l in &self.q {
                f.write_all(l.as_bytes())?;
                f.write_all(b"\n")?;
            }
            f.sync_data()?;
            fs::rename(&tmp, p)
        })();
        if let Err(e) = r {
            tracing::warn!(error = %e, "버퍼 파일 정리 실패(메모리로 계속)");
        }
    }
}

fn create_private(p: &Path, truncate: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).mode(0o600);
    if truncate {
        o.write(true).truncate(true);
    } else {
        o.append(true);
    }
    o.open(p)
}

fn append(p: &Path, line: &str) -> std::io::Result<()> {
    let mut f = create_private(p, false)?;
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    f.write_all(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("raitaru-buf-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d.join("buffer.jsonl")
    }

    #[test]
    fn fifo_and_cap_drops_oldest() {
        let mut b = Buffer::memory(3, 1 << 20);
        for i in 0..5 {
            b.push(format!("{{\"i\":{i}}}"));
        }
        assert_eq!(b.len(), 3);
        assert_eq!(b.dropped(), 2);
        assert_eq!(b.front(), Some("{\"i\":2}"));
        b.pop_front();
        assert_eq!(b.front(), Some("{\"i\":3}"));
    }

    #[test]
    fn byte_cap() {
        let mut b = Buffer::memory(100, 25);
        for i in 0..5 {
            b.push(format!("{{\"i\":{i}}}")); // 7바이트 + 개행
        }
        assert!(b.bytes() <= 25);
        assert_eq!(b.len(), 3);
        assert_eq!(b.front(), Some("{\"i\":2}"));
    }

    #[test]
    fn survives_restart_and_cleans_file() {
        let p = tmp("restart");
        {
            let mut b = Buffer::open(p.clone(), 10, 1 << 20);
            b.push("{\"i\":1}".into());
            b.push("{\"i\":2}".into());
        }
        let mode = fs::metadata(&p).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o600
        );
        let mut b = Buffer::open(p.clone(), 10, 1 << 20);
        assert_eq!(b.len(), 2);
        assert_eq!(b.front(), Some("{\"i\":1}"));
        b.pop_front();
        // 다시 열면 꺼낸 것은 없다(꺼낼 때 정리). 일부는 남을 수 있으나 여기서는 비면 파일이 지워짐.
        b.pop_front();
        assert!(!p.exists());
        let b = Buffer::open(p.clone(), 10, 1 << 20);
        assert!(b.is_empty());
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn eviction_appends_instead_of_rewriting() {
        let p = tmp("evict");
        let mut b = Buffer::open(p.clone(), 2, 1 << 20);
        for i in 0..5 {
            b.push(format!("{{\"i\":{i}}}"));
        }
        // 버린 3줄은 아직 파일 앞쪽에 남아 있다(정리 전).
        assert_eq!(fs::read_to_string(&p).unwrap().lines().count(), 5);
        // 다시 열면 한도가 적용돼 최신 2개만 남는다.
        let b = Buffer::open(p.clone(), 2, 1 << 20);
        assert_eq!(b.len(), 2);
        assert_eq!(b.front(), Some("{\"i\":3}"));
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn unreadable_file_is_kept() {
        let p = tmp("unreadable");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, [0xff, 0xfe, b'\n']).unwrap(); // UTF-8 아님
        let mut b = Buffer::open(p.clone(), 10, 1 << 20);
        assert!(b.is_empty());
        b.push("{\"i\":1}".into());
        b.pop_front();
        assert_eq!(fs::read(&p).unwrap(), [0xff, 0xfe, b'\n']);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn reopen_applies_cap() {
        let p = tmp("cap");
        {
            let mut b = Buffer::open(p.clone(), 10, 1 << 20);
            for i in 0..6 {
                b.push(format!("{{\"i\":{i}}}"));
            }
        }
        let b = Buffer::open(p.clone(), 2, 1 << 20);
        assert_eq!(b.len(), 2);
        assert_eq!(b.front(), Some("{\"i\":4}"));
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }
}
