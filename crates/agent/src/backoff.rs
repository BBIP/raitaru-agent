//! 지수 백오프 + jitter. 실패할 때마다 대기 상한을 두 배로 늘리고, 실제 대기는 상한의 절반~전체 중 무작위다.

use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

/// 외부 의존성 없는 난수(표준 라이브러리 SipHash 무작위 키). 보안 용도가 아니다.
pub fn rand_u64() -> u64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    h.finish()
}

#[derive(Debug, Clone)]
pub struct Backoff {
    base: Duration,
    max: Duration,
    attempt: u32,
}

impl Backoff {
    pub fn new(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max: max.max(base),
            attempt: 0,
        }
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn attempts(&self) -> u32 {
        self.attempt
    }

    /// 다음 대기 시간. `r`은 난수(테스트에서 고정).
    pub fn next_delay(&mut self, r: u64) -> Duration {
        let cap = self
            .base
            .saturating_mul(1u32 << self.attempt.min(20))
            .min(self.max);
        self.attempt = self.attempt.saturating_add(1);
        let half = cap / 2;
        let span = (cap - half).as_millis().max(1) as u64;
        half + Duration::from_millis(r % span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_exponentially_with_jitter_and_cap() {
        let mut b = Backoff::new(Duration::from_secs(5), Duration::from_secs(60));
        let caps = [5, 10, 20, 40, 60, 60];
        for cap in caps {
            let d = b.next_delay(rand_u64());
            let cap = Duration::from_secs(cap);
            assert!(d >= cap / 2 && d <= cap, "{d:?} vs {cap:?}");
        }
        b.reset();
        assert!(b.next_delay(0) <= Duration::from_secs(5));
    }

    #[test]
    fn jitter_bounds() {
        let mut lo = Backoff::new(Duration::from_secs(10), Duration::from_secs(10));
        assert_eq!(lo.next_delay(0), Duration::from_secs(5));
        let mut hi = Backoff::new(Duration::from_secs(10), Duration::from_secs(10));
        assert!(hi.next_delay(u64::MAX) < Duration::from_secs(10));
    }
}
