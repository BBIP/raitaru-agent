//! 5초 샘플 → 전송 창 통계(avg/min/max/latest/valid_count), 누적 카운터 차분.
//!
//! 규칙:
//! - 결측(`None`)은 0이 아니다. 평균·최소·최대는 값이 있는 샘플만으로 계산한다.
//! - `latest`는 창 안의 마지막 유효값이다(마지막 샘플이 결측이어도 직전 값을 남긴다).
//! - 누적 카운터의 첫 샘플, 카운터 감소(리셋·장치 교체·재부팅), 시간 점프(suspend·시계 변경)는 결측이다.

use std::time::Duration;

use raitaru_protocol::telemetry::Stat;

/// 창 안의 샘플을 모은다. 유한하지 않은 값(NaN, ∞)은 결측으로 본다.
#[derive(Debug, Clone, Default)]
pub struct StatAcc {
    sum: f64,
    count: u16,
    min: Option<f64>,
    max: Option<f64>,
    latest: Option<f64>,
}

impl StatAcc {
    pub fn push(&mut self, v: Option<f64>) {
        let Some(v) = v.filter(|x| x.is_finite()) else {
            return;
        };
        self.sum += v;
        self.count = self.count.saturating_add(1);
        self.min = Some(self.min.map_or(v, |m| m.min(v)));
        self.max = Some(self.max.map_or(v, |m| m.max(v)));
        self.latest = Some(v);
    }

    pub fn finish(&self) -> Stat {
        Stat {
            avg: (self.count > 0).then(|| self.sum / f64::from(self.count)),
            min: self.min,
            max: self.max,
            latest: self.latest,
            valid_count: self.count,
        }
    }
}

/// 누적 카운터 차분을 결측으로 만든 이유. 문자열은 telemetry `missing.reason`에 그대로 쓴다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateMissing {
    /// 이전 값이 없다(Agent 시작, 장치 새로 나타남).
    FirstSample,
    /// 카운터가 줄었다(리셋, 장치 교체, 재부팅 뒤 같은 이름).
    CounterReset,
    /// 두 샘플 사이 monotonic 간격이 0.
    ZeroInterval,
    /// 벽시계와 monotonic 시계의 차이가 커졌다(suspend/resume, 시계 변경).
    TimeJump,
}

impl RateMissing {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FirstSample => "first_sample",
            Self::CounterReset => "counter_reset",
            Self::ZeroInterval => "zero_interval",
            Self::TimeJump => "time_jump",
        }
    }
}

/// 초당 증가율. `dt`는 monotonic 간격이다.
pub fn counter_rate(prev: Option<u64>, cur: u64, dt: Duration) -> Result<f64, RateMissing> {
    match prev {
        None => Err(RateMissing::FirstSample),
        Some(p) if cur < p => Err(RateMissing::CounterReset),
        Some(_) if dt.is_zero() => Err(RateMissing::ZeroInterval),
        Some(p) => Ok((cur - p) as f64 / dt.as_secs_f64()),
    }
}

/// 두 샘플 사이 벽시계 간격(`wall_ms`, 음수 가능)과 monotonic 간격이 `tolerance` 이상 어긋나면 시간 점프다.
///
/// Linux의 monotonic 시계는 suspend 동안 멈추고 벽시계는 흐른다. NTP 계단 조정이나 수동 변경도 같은 모양이다.
/// 점프가 있으면 Agent는 지금 창을 닫고 새 창을 시작한다(창 시각이 거꾸로 가지 않게).
pub fn is_time_jump(mono: Duration, wall_ms: i64, tolerance: Duration) -> bool {
    let mono_ms = i64::try_from(mono.as_millis()).unwrap_or(i64::MAX);
    let tol_ms = i64::try_from(tolerance.as_millis()).unwrap_or(i64::MAX);
    wall_ms.saturating_sub(mono_ms).saturating_abs() > tol_ms
}

/// 같은 boot_id 안에서 단조 증가하는 sequence. Agent를 다시 시작해도 줄지 않도록
/// 부팅 후 경과 시간(`/proc/uptime`, suspend 포함)을 바탕으로 하고, 같은 프로세스 안에서는 엄격히 늘린다.
#[derive(Debug, Clone, Default)]
pub struct Sequencer {
    last: Option<u64>,
}

impl Sequencer {
    /// `uptime_ms`를 읽지 못하면 `None`을 넘긴다(그때는 직전 값 + 1).
    pub fn next(&mut self, uptime_ms: Option<u64>) -> u64 {
        let base = uptime_ms.unwrap_or(0);
        let n = match self.last {
            Some(l) => base.max(l.saturating_add(1)),
            None => base,
        };
        self.last = Some(n);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_ignores_missing_and_non_finite() {
        let mut a = StatAcc::default();
        for v in [Some(10.0), None, Some(f64::NAN), Some(30.0), Some(20.0)] {
            a.push(v);
        }
        let s = a.finish();
        assert_eq!(s.valid_count, 3);
        assert_eq!(s.avg, Some(20.0));
        assert_eq!(s.min, Some(10.0));
        assert_eq!(s.max, Some(30.0));
        assert_eq!(s.latest, Some(20.0));
    }

    #[test]
    fn stat_latest_keeps_last_valid() {
        let mut a = StatAcc::default();
        a.push(Some(5.0));
        a.push(None);
        assert_eq!(a.finish().latest, Some(5.0));
    }

    #[test]
    fn empty_stat_is_all_null_not_zero() {
        let s = StatAcc::default().finish();
        assert_eq!(s, Stat::default());
        assert_eq!(s.avg, None);
    }

    #[test]
    fn rate_normal() {
        assert_eq!(
            counter_rate(Some(1000), 6000, Duration::from_secs(5)),
            Ok(1000.0)
        );
    }

    #[test]
    fn rate_first_sample() {
        assert_eq!(
            counter_rate(None, 6000, Duration::from_secs(5)),
            Err(RateMissing::FirstSample)
        );
    }

    #[test]
    fn rate_counter_reset_is_missing_not_negative() {
        assert_eq!(
            counter_rate(Some(6000), 10, Duration::from_secs(5)),
            Err(RateMissing::CounterReset)
        );
    }

    #[test]
    fn rate_zero_interval() {
        assert_eq!(
            counter_rate(Some(1), 2, Duration::ZERO),
            Err(RateMissing::ZeroInterval)
        );
    }

    #[test]
    fn time_jump_detects_suspend_and_clock_step() {
        let tol = Duration::from_secs(10);
        let five = Duration::from_secs(5);
        // 정상: 벽시계와 monotonic이 거의 같다.
        assert!(!is_time_jump(five, 5_020, tol));
        // suspend 1시간: monotonic은 5초, 벽시계는 1시간 흘렀다.
        assert!(is_time_jump(five, 3_600_000, tol));
        // 시계를 뒤로 돌림.
        assert!(is_time_jump(five, -60_000, tol));
    }

    #[test]
    fn sequencer_is_strictly_increasing() {
        let mut s = Sequencer::default();
        assert_eq!(s.next(Some(1_000)), 1_000);
        // uptime 해상도가 낮아 같은 값이 와도 늘어난다.
        assert_eq!(s.next(Some(1_000)), 1_001);
        // uptime을 못 읽어도 줄지 않는다.
        assert_eq!(s.next(None), 1_002);
        assert_eq!(s.next(Some(9_000)), 9_000);
    }

    #[test]
    fn sequencer_restarts_after_reboot() {
        // 재부팅하면 새 boot_id와 함께 Sequencer도 새로 만들어지고 uptime 기준으로 다시 작게 시작한다.
        let mut before = Sequencer::default();
        before.next(Some(86_400_000));
        let mut after = Sequencer::default();
        assert!(after.next(Some(30_000)) < 86_400_000);
    }
}
