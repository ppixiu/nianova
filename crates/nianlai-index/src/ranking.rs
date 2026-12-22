//! Bounded usage and recency weighting shared by the service and local index.

use std::collections::BTreeMap;

pub const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageStats {
    pub open_count: u64,
    pub last_opened_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct RankingContext {
    pub now_ms: i64,
    pub usage: BTreeMap<String, UsageStats>,
}

pub fn frequency_bonus(count: u64) -> i64 {
    i64::from(count.saturating_add(1).ilog2().min(8)) * 30
}

fn decayed(max: i64, half_life_days: i64, timestamp: Option<i64>, now_ms: i64) -> i64 {
    let Some(timestamp) = timestamp.filter(|ts| *ts > 0) else {
        return 0;
    };
    let age_days = now_ms.saturating_sub(timestamp).max(0) / DAY_MS;
    max * half_life_days / (half_life_days + age_days)
}

pub fn opened_bonus(millis: Option<i64>, now_ms: i64) -> i64 {
    decayed(180, 7, millis, now_ms)
}

pub fn created_bonus(seconds: Option<u64>, now_ms: i64) -> i64 {
    decayed(
        80,
        3,
        seconds.and_then(|s| i64::try_from(s).ok()?.checked_mul(1000)),
        now_ms,
    )
}

pub fn context_bonus(
    is_app: bool,
    usage: Option<&UsageStats>,
    created_ts: Option<u64>,
    now_ms: i64,
) -> i64 {
    i64::from(is_app) * 100
        + usage.map_or(0, |usage| {
            frequency_bonus(usage.open_count) + opened_bonus(usage.last_opened_at_ms, now_ms)
        })
        + created_bonus(created_ts, now_ms)
}

pub fn rank_score(base_score: i64, bonus: i64) -> i64 {
    let base = base_score.max(0);
    (base / 1000)
        .saturating_mul(10_000)
        .saturating_add(base % 1000)
        .saturating_add(bonus.clamp(0, 600))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_bounds_units_and_ties() {
        let now = 1_750_000_000_000;
        assert_eq!(rank_score(10_000, 0), 100_000);
        assert_eq!(rank_score(9_500, 600), 91_100);
        assert!(rank_score(10_000, 0) > rank_score(3_999, 600));
        assert_eq!(frequency_bonus(0), 0);
        assert_eq!(frequency_bonus(u64::MAX), 240);
        assert_eq!(opened_bonus(Some(now - 7 * DAY_MS), now), 90);
        assert_eq!(
            created_bonus(Some((now / 1000 - 3 * 86400) as u64), now),
            40
        );
        assert_eq!(opened_bonus(None, now), 0);
        assert_eq!(opened_bonus(Some(now + DAY_MS), now), 180);
        let usage = UsageStats {
            open_count: u64::MAX,
            last_opened_at_ms: Some(now),
        };
        assert_eq!(
            context_bonus(true, Some(&usage), Some((now / 1000) as u64), now),
            600
        );
    }
}
