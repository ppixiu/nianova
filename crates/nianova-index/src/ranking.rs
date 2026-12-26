//! Bounded usage and recency weighting shared by the service and local index.

use std::collections::BTreeMap;

pub const DAY_MS: i64 = 86_400_000;
pub const MAX_FREQUENCY_BONUS: i64 = 480;
pub const MAX_OPENED_BONUS: i64 = 720;
pub const MAX_CREATED_BONUS: i64 = 360;
pub const MAX_MODIFIED_BONUS: i64 = 280;
pub const APP_NAME_PRIORITY_BONUS: i64 = 1_800;
pub const APP_FUZZY_PRIORITY_BONUS: i64 = 600;
pub const MAX_BONUS: i64 = 4_000;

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
    if count == 0 {
        return 0;
    }
    (i64::from(count.min(4_096).ilog2()) + 1)
        .saturating_mul(40)
        .min(MAX_FREQUENCY_BONUS)
}

fn decayed(max: i64, half_life_days: i64, timestamp_ms: Option<i64>, now_ms: i64) -> i64 {
    if now_ms <= 0 {
        return 0;
    }
    let Some(timestamp) = timestamp_ms.filter(|ts| *ts > 0) else {
        return 0;
    };
    let age_ms = i128::from(now_ms.saturating_sub(timestamp).max(0));
    let half_life_ms = i128::from(half_life_days) * i128::from(DAY_MS);
    (i128::from(max) * half_life_ms / (half_life_ms + age_ms)) as i64
}

pub fn opened_bonus(millis: Option<i64>, now_ms: i64) -> i64 {
    decayed(MAX_OPENED_BONUS, 7, millis, now_ms)
}

pub fn created_bonus(seconds: Option<u64>, now_ms: i64) -> i64 {
    decayed(
        MAX_CREATED_BONUS,
        3,
        seconds.and_then(|s| i64::try_from(s).ok()?.checked_mul(1000)),
        now_ms,
    )
}

pub fn modified_bonus(seconds: Option<i64>, now_ms: i64) -> i64 {
    decayed(
        MAX_MODIFIED_BONUS,
        7,
        seconds.and_then(|s| s.checked_mul(1000)),
        now_ms,
    )
}

pub fn recency_bonus(created_ts: Option<u64>, modified_ts: Option<i64>, now_ms: i64) -> i64 {
    created_bonus(created_ts, now_ms).max(modified_bonus(modified_ts, now_ms))
}

pub fn app_priority_bonus(is_app: bool, base_score: i64) -> i64 {
    if !is_app {
        return 0;
    }
    if base_score >= crate::search::SCORE_PINYIN_PARTIAL {
        APP_NAME_PRIORITY_BONUS
    } else if base_score >= crate::search::SCORE_FUZZY_BASE {
        APP_FUZZY_PRIORITY_BONUS
    } else {
        0
    }
}

pub fn rank_score(base_score: i64, bonus: i64) -> i64 {
    base_score.max(0).saturating_add(bonus.clamp(0, MAX_BONUS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_bounds_units_and_half_lives() {
        let now = 1_750_000_000_000;
        assert_eq!(rank_score(10_000, 0), 10_000);
        assert_eq!(rank_score(9_500, 600), 10_100);
        assert_eq!(rank_score(10_000, i64::MAX), 10_000 + MAX_BONUS);
        assert_eq!(rank_score(10_000, -50), 10_000);
        assert_eq!(rank_score(-10, 10), 10);
        assert_eq!(rank_score(i64::MAX, MAX_BONUS), i64::MAX);

        assert_eq!(frequency_bonus(0), 0);
        assert_eq!(frequency_bonus(1), 40);
        assert_eq!(frequency_bonus(u64::MAX), MAX_FREQUENCY_BONUS);

        assert_eq!(opened_bonus(Some(now), now), MAX_OPENED_BONUS);
        assert_eq!(opened_bonus(Some(now - 7 * DAY_MS), now), 360);
        assert_eq!(opened_bonus(None, now), 0);
        assert_eq!(opened_bonus(Some(0), now), 0);
        assert_eq!(opened_bonus(Some(-5), now), 0);
        assert_eq!(opened_bonus(Some(now + DAY_MS), now), MAX_OPENED_BONUS);
        assert_eq!(opened_bonus(Some(now), 0), 0);

        assert_eq!(
            created_bonus(Some((now / 1000 - 3 * 86_400) as u64), now),
            180
        );
        assert_eq!(
            created_bonus(Some((now / 1000) as u64), now),
            MAX_CREATED_BONUS
        );
        assert_eq!(created_bonus(None, now), 0);
        assert_eq!(created_bonus(Some(u64::MAX), now), 0);
        assert_eq!(created_bonus(Some(0), now), 0);

        assert_eq!(modified_bonus(Some(now / 1000 - 7 * 86_400), now), 140);
        assert_eq!(modified_bonus(Some(now / 1000), now), MAX_MODIFIED_BONUS);
        assert_eq!(modified_bonus(None, now), 0);
        assert_eq!(modified_bonus(Some(-1), now), 0);

        let created_now = Some((now / 1000) as u64);
        assert_eq!(recency_bonus(created_now, Some(now / 1000), now), 360);
        assert_eq!(recency_bonus(None, Some(now / 1000 - 7 * 86_400), now), 140);
        assert_eq!(recency_bonus(None, None, now), 0);
    }

    #[test]
    fn bonuses_are_monotonic_and_bounded() {
        let now = 1_750_000_000_000;
        let counts = [0, 1, 2, 3, 4, 8, 16, 64, 256, 1024, 4096, 100_000, u64::MAX];
        for pair in counts.windows(2) {
            let a = frequency_bonus(pair[0]);
            let b = frequency_bonus(pair[1]);
            assert!((0..=MAX_FREQUENCY_BONUS).contains(&a) && a <= b);
        }

        let ages_ms = [0, DAY_MS, 7 * DAY_MS, 30 * DAY_MS, 365 * DAY_MS];
        for pair in ages_ms.windows(2) {
            let newer_open = opened_bonus(Some(now - pair[0]), now);
            let older_open = opened_bonus(Some(now - pair[1]), now);
            assert!(newer_open >= older_open && older_open >= 0);
            let newer_mod = modified_bonus(Some((now - pair[0]) / 1000), now);
            let older_mod = modified_bonus(Some((now - pair[1]) / 1000), now);
            assert!(newer_mod >= older_mod && older_mod >= 0);
        }
        for pair in [0i64, 3, 14, 60].windows(2) {
            let a = created_bonus(Some((now / 1000 - pair[0] * 86_400) as u64), now);
            let b = created_bonus(Some((now / 1000 - pair[1] * 86_400) as u64), now);
            assert!(a >= b && (0..=MAX_CREATED_BONUS).contains(&a));
        }
    }

    #[test]
    fn app_priority_and_rank_score_satisfy_sorting_invariants() {
        assert_eq!(app_priority_bonus(false, 10_000), 0);
        assert_eq!(app_priority_bonus(false, 2_500), 0);
        assert_eq!(app_priority_bonus(true, 10_000), APP_NAME_PRIORITY_BONUS);
        assert_eq!(app_priority_bonus(true, 8_500), APP_NAME_PRIORITY_BONUS);
        assert_eq!(app_priority_bonus(true, 6_000), APP_NAME_PRIORITY_BONUS);
        assert_eq!(app_priority_bonus(true, 5_999), APP_FUZZY_PRIORITY_BONUS);
        assert_eq!(app_priority_bonus(true, 2_000), APP_FUZZY_PRIORITY_BONUS);
        assert_eq!(app_priority_bonus(true, 1_999), 0);
        assert_eq!(app_priority_bonus(true, 1_000), 0);

        let max_file_usage_and_recency = MAX_FREQUENCY_BONUS + MAX_OPENED_BONUS + MAX_CREATED_BONUS;
        // (a) Same match tier: unopened app beats even maxed-out file MRU + recency.
        assert!(
            rank_score(6_500, app_priority_bonus(true, 6_500))
                > rank_score(6_500, max_file_usage_and_recency)
        );

        // (c) Exact filename hit beats weak fuzzy or path-only app with max usage and recency.
        let fuzzy_app_max = rank_score(3_999, 1_560 + app_priority_bonus(true, 3_999));
        let path_app_max = rank_score(1_000, 1_560 + app_priority_bonus(true, 1_000));
        assert!(rank_score(10_000, 0) > fuzzy_app_max);
        assert!(rank_score(10_000, 0) > path_app_max);

        // (e) Legacy base ordering: exact > prefix > substring > fuzzy on linear scale.
        assert!(rank_score(10_000, 0) > rank_score(8_500, 0));
        assert!(rank_score(8_500, 0) > rank_score(6_500, 0));
        assert!(rank_score(6_500, 0) > rank_score(3_000, 0));
    }
}
