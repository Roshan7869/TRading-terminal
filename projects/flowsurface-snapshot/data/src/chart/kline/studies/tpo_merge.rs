//! Composite TPO profiles over neighbouring completed sessions.
//!
//! A merge sums the TPO counts of its members per price. Each member's letter
//! periods are offset so they stay distinct, and POC and value area are
//! recomputed on the summed rows. Groups are fixed blocks of the calendar, so
//! loading older history never regroups what is already on screen. Only
//! completed sessions merge: a developing
//! or incomplete session stays on its own profile. The incremental session
//! cache is not touched; composites are a second layer over it, cached per
//! group and recomputed only when a member profile changes.

use super::MAX_PROFILE_PRICE_ROWS;
use super::tpo::{
    MAX_TPO_VALUE_AREA_PERCENT, MIN_TPO_VALUE_AREA_PERCENT, TpoAnchor, TpoProfile,
    TpoProfileStatus, TpoRow, repeated_extremes, value_area_indexes,
};
use chrono::Datelike;
use exchange::unit::price::{Price, PriceStep};
use exchange::{Timeframe, UnixMs};
use std::collections::BTreeMap;

/// Session counts offered by the "Merge sessions" setting; 1 is off.
pub const TPO_MERGE_CHOICES: [u8; 4] = [1, 2, 3, 5];

/// Default setting: every session is drawn on its own.
pub const fn default_tpo_merge_sessions() -> u8 {
    1
}

/// Largest choice not above the requested count, so a stored value never
/// merges more sessions than the setting offers.
pub const fn normalized_merge_sessions(requested: u8) -> u8 {
    match requested {
        0 | 1 => 1,
        2 => 2,
        3 | 4 => 3,
        _ => 5,
    }
}

/// Position of the session starting at `start` in the anchor's calendar;
/// neighbouring sessions differ by one.
fn session_ordinal(anchor: TpoAnchor, start: UnixMs) -> i64 {
    let start = anchor.floor(start);
    let days = (start.as_u64() / Timeframe::D1.to_milliseconds()) as i64;
    match anchor {
        TpoAnchor::Daily => days,
        TpoAnchor::Weekly => days.div_euclid(7),
        TpoAnchor::Monthly => start.as_datetime_utc().map_or(days, |time| {
            i64::from(time.year()) * 12 + i64::from(time.month0())
        }),
    }
}

/// Row step a session was built with. A wide session is built on a multiple
/// of the chart's step so that it stays within the row limit.
fn row_step(profile: &TpoProfile, fallback: PriceStep) -> PriceStep {
    match profile.rows.as_slice() {
        [first, second, ..] => PriceStep {
            units: (second.price.units - first.price.units).max(fallback.units),
        },
        _ => fallback,
    }
}

/// Combine completed sessions into one profile. Returns `None` when a member
/// is not complete or has no range. The rows use the coarsest member step,
/// coarsened further if the merged range needs it.
pub fn merge_sessions(
    members: &[TpoProfile],
    price_step: PriceStep,
    value_area_percent: u8,
) -> Option<TpoProfile> {
    let first = members.first()?;
    let last = members.last()?;

    let mut high: Option<Price> = None;
    let mut low: Option<Price> = None;
    let mut step = price_step;
    for member in members {
        if member.status != TpoProfileStatus::Complete {
            return None;
        }
        let member_high = member.session_high?;
        let member_low = member.session_low?;
        high = Some(high.map_or(member_high, |current| current.max(member_high)));
        low = Some(low.map_or(member_low, |current| current.min(member_low)));
        step.units = step.units.max(row_step(member, price_step).units);
    }
    let (high, low) = (high?, low?);
    let step = step.coarsened_to_fit(low, high, MAX_PROFILE_PRICE_ROWS)?;
    let (high, low) = (high.floor_to_step(step), low.floor_to_step(step));

    let mut counts: BTreeMap<Price, Vec<u16>> = BTreeMap::new();
    let mut period_count = 0usize;
    for member in members {
        for row in &member.rows {
            let periods = counts.entry(row.price.floor_to_step(step)).or_default();
            for period in &row.periods {
                let index = u16::try_from(period_count + usize::from(*period)).ok()?;
                periods.push(index);
            }
        }
        period_count += member.period_count;
    }
    // Rows folded into a coarser one count each period once.
    for periods in counts.values_mut() {
        periods.sort_unstable();
        periods.dedup();
    }
    let row_count = Price::steps_between_inclusive(low, high, step)?;
    if row_count > MAX_PROFILE_PRICE_ROWS {
        return None;
    }

    let rows = (0..row_count)
        .map(|index| {
            let price = low.checked_add_steps(index as i64, step)?;
            Some(TpoRow {
                price,
                periods: counts.remove(&price).unwrap_or_default(),
            })
        })
        .collect::<Option<Vec<_>>>()?;

    let value_area_percent =
        value_area_percent.clamp(MIN_TPO_VALUE_AREA_PERCENT, MAX_TPO_VALUE_AREA_PERCENT);
    let (poc_index, vah_index, val_index) = value_area_indexes(&rows, value_area_percent);
    let price_at = |index: Option<usize>| index.and_then(|index| rows.get(index)).map(|r| r.price);
    let poc = price_at(poc_index);
    let vah = price_at(vah_index);
    let val = price_at(val_index);
    let single_prints = rows
        .iter()
        .filter(|row| row.count() == 1)
        .map(|row| row.price)
        .collect();
    let poor_highs = repeated_extremes(&rows, true);
    let poor_lows = repeated_extremes(&rows, false);

    Some(TpoProfile {
        start: first.start,
        end: last.end,
        period_count,
        rows,
        session_high: Some(high),
        session_low: Some(low),
        // A composite has no single opening range; the field is left empty
        // rather than taken from one member.
        initial_balance_high: None,
        initial_balance_low: None,
        poc,
        vah,
        val,
        single_prints,
        poor_highs,
        poor_lows,
        status: TpoProfileStatus::Complete,
    })
}

#[derive(Debug, Clone, PartialEq)]
struct CachedComposite {
    members: Vec<TpoProfile>,
    price_step: PriceStep,
    value_area_percent: u8,
    profile: TpoProfile,
}

/// Second cache layer over completed session profiles. Groups are reused by
/// position; a group is recomputed only when its members or settings change.
#[derive(Debug, Default, Clone)]
pub struct TpoMergeCache {
    composites: Vec<CachedComposite>,
}

impl TpoMergeCache {
    /// Profiles to draw for `sessions` (in time order) at `merge` sessions per
    /// composite. A merge of 1 returns the sessions unchanged. Completed
    /// neighbours in the same calendar block of `merge` sessions combine, so
    /// a group at either edge may hold fewer members. Developing and
    /// incomplete sessions pass through on their own.
    pub fn merged(
        &mut self,
        sessions: &[TpoProfile],
        merge: u8,
        anchor: TpoAnchor,
        price_step: PriceStep,
        value_area_percent: u8,
    ) -> Vec<TpoProfile> {
        let merge = normalized_merge_sessions(merge);
        if merge == 1 {
            self.composites.clear();
            return sessions.to_vec();
        }

        let mut out = Vec::with_capacity(sessions.len());
        let mut slot = 0usize;
        let mut index = 0usize;
        while index < sessions.len() {
            if sessions[index].status != TpoProfileStatus::Complete {
                out.push(sessions[index].clone());
                index += 1;
                continue;
            }
            let block = |session: &TpoProfile| {
                session_ordinal(anchor, session.start).div_euclid(i64::from(merge))
            };
            let current = block(&sessions[index]);
            let run_end = sessions[index..]
                .iter()
                .position(|session| {
                    session.status != TpoProfileStatus::Complete || block(session) != current
                })
                .map_or(sessions.len(), |offset| index + offset);
            let chunk = &sessions[index..run_end];
            if let [single] = chunk {
                out.push(single.clone());
            } else if let Some(profile) =
                self.composite(slot, chunk, price_step, value_area_percent)
            {
                out.push(profile);
                slot += 1;
            } else {
                out.extend(chunk.iter().cloned());
            }
            index = run_end;
        }
        self.composites.truncate(slot);
        out
    }

    fn composite(
        &mut self,
        slot: usize,
        members: &[TpoProfile],
        price_step: PriceStep,
        value_area_percent: u8,
    ) -> Option<TpoProfile> {
        if let Some(cached) = self.composites.get(slot)
            && cached.members == members
            && cached.price_step == price_step
            && cached.value_area_percent == value_area_percent
        {
            return Some(cached.profile.clone());
        }
        let profile = merge_sessions(members, price_step, value_area_percent)?;
        let entry = CachedComposite {
            members: members.to_vec(),
            price_step,
            value_area_percent,
            profile: profile.clone(),
        };
        if let Some(cached) = self.composites.get_mut(slot) {
            *cached = entry;
        } else {
            self.composites.push(entry);
        }
        Some(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::UnixMs;

    fn step() -> PriceStep {
        PriceStep { units: 1 }
    }

    fn price(value: i64) -> Price {
        Price::from_units(value)
    }

    const DAY: u64 = 86_400_000;

    /// A complete session whose rows are `(price, period indices)`.
    fn session(start: u64, rows: &[(i64, &[u16])], period_count: usize) -> TpoProfile {
        let rows: Vec<TpoRow> = rows
            .iter()
            .map(|(value, periods)| TpoRow {
                price: price(*value),
                periods: periods.to_vec(),
            })
            .collect();
        let low = rows.first().map(|row| row.price);
        let high = rows.last().map(|row| row.price);
        TpoProfile {
            start: UnixMs::new(start),
            end: UnixMs::new(start + DAY),
            period_count,
            rows,
            session_high: high,
            session_low: low,
            initial_balance_high: None,
            initial_balance_low: None,
            poc: None,
            vah: None,
            val: None,
            single_prints: Vec::new(),
            poor_highs: Vec::new(),
            poor_lows: Vec::new(),
            status: TpoProfileStatus::Complete,
        }
    }

    fn developing(start: u64) -> TpoProfile {
        let mut profile = session(start, &[(10, &[0])], 1);
        profile.status = TpoProfileStatus::Developing;
        profile
    }

    #[test]
    fn merge_sums_counts_and_keeps_periods_distinct() {
        let a = session(0, &[(10, &[0]), (11, &[0, 1])], 2);
        let b = session(DAY, &[(11, &[0]), (12, &[0])], 1);
        let merged = merge_sessions(&[a, b], step(), 70).expect("merge");

        assert_eq!(merged.period_count, 3);
        assert_eq!(merged.start, UnixMs::new(0));
        assert_eq!(merged.end, UnixMs::new(2 * DAY));
        let counts: Vec<usize> = merged.rows.iter().map(TpoRow::count).collect();
        assert_eq!(counts, vec![1, 3, 1]);
        // Member two's period 0 becomes composite period 2.
        assert_eq!(merged.rows[1].periods, vec![0, 1, 2]);
        assert_eq!(merged.rows[2].periods, vec![2]);
        assert_eq!(merged.session_low, Some(price(10)));
        assert_eq!(merged.session_high, Some(price(12)));
    }

    #[test]
    fn merge_recomputes_poc_and_value_area_on_summed_rows() {
        // Each member alone has its POC at 10; the summed profile moves it to 11.
        let a = session(0, &[(10, &[0, 1, 2]), (11, &[0])], 3);
        let b = session(DAY, &[(10, &[0]), (11, &[0, 1, 2, 3])], 4);
        let merged = merge_sessions(&[a, b], step(), 100).expect("merge");
        assert_eq!(merged.poc, Some(price(11)));
        assert_eq!(merged.vah, Some(price(11)));
        assert_eq!(merged.val, Some(price(10)));
        assert!(merged.single_prints.is_empty());
    }

    #[test]
    fn merge_fills_price_gaps_with_empty_rows_and_marks_single_prints() {
        let a = session(0, &[(10, &[0])], 1);
        let b = session(DAY, &[(12, &[0])], 1);
        let merged = merge_sessions(&[a, b], step(), 70).expect("merge");
        let counts: Vec<usize> = merged.rows.iter().map(TpoRow::count).collect();
        assert_eq!(counts, vec![1, 0, 1]);
        assert_eq!(merged.single_prints, vec![price(10), price(12)]);
    }

    #[test]
    fn merge_refuses_incomplete_or_developing_members() {
        let mut incomplete = session(0, &[(10, &[0])], 1);
        incomplete.status = TpoProfileStatus::Incomplete;
        let complete = session(DAY, &[(10, &[0])], 1);
        assert!(merge_sessions(&[incomplete, complete.clone()], step(), 70).is_none());
        assert!(merge_sessions(&[complete, developing(2 * DAY)], step(), 70).is_none());
    }

    #[test]
    fn merged_list_leaves_the_running_session_on_its_own() {
        let sessions = vec![
            session(0, &[(10, &[0])], 1),
            session(DAY, &[(11, &[0])], 1),
            session(2 * DAY, &[(12, &[0])], 1),
            developing(3 * DAY),
        ];
        let mut cache = TpoMergeCache::default();
        let out = cache.merged(&sessions, 2, TpoAnchor::Daily, step(), 70);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].start, UnixMs::new(0));
        assert_eq!(out[0].end, UnixMs::new(2 * DAY));
        // The newest completed session has no partner and shows as it is.
        assert_eq!(out[1].start, UnixMs::new(2 * DAY));
        assert_eq!(out[1].period_count, 1);
        assert_eq!(out[2].status, TpoProfileStatus::Developing);
    }

    #[test]
    fn merge_of_one_returns_sessions_unchanged() {
        let sessions = vec![session(0, &[(10, &[0])], 1), developing(DAY)];
        let mut cache = TpoMergeCache::default();
        assert_eq!(
            cache.merged(&sessions, 1, TpoAnchor::Daily, step(), 70),
            sessions
        );
    }

    #[test]
    fn composite_is_reused_until_a_member_changes() {
        let mut sessions = vec![
            session(0, &[(10, &[0])], 1),
            session(DAY, &[(11, &[0])], 1),
            developing(2 * DAY),
        ];
        let mut cache = TpoMergeCache::default();
        let first = cache.merged(&sessions, 2, TpoAnchor::Daily, step(), 70);
        assert_eq!(cache.composites.len(), 1);
        let cached_profile = cache.composites[0].profile.clone();

        // Same members: the stored composite is returned as it is.
        assert_eq!(
            cache.merged(&sessions, 2, TpoAnchor::Daily, step(), 70),
            first
        );
        assert_eq!(cache.composites[0].profile, cached_profile);

        // A changed member rebuilds the composite.
        sessions[1].rows[0].periods.push(1);
        sessions[1].period_count = 2;
        let changed = cache.merged(&sessions, 2, TpoAnchor::Daily, step(), 70);
        assert_ne!(changed[0], first[0]);
        assert_eq!(changed[0].rows[1].count(), 2);
    }

    #[test]
    fn a_changed_value_area_rebuilds_the_composite() {
        let sessions = vec![
            session(0, &[(10, &[0, 1]), (11, &[0])], 2),
            session(DAY, &[(10, &[0]), (11, &[0])], 1),
        ];
        let mut cache = TpoMergeCache::default();
        let wide = cache.merged(&sessions, 2, TpoAnchor::Daily, step(), 100);
        let narrow = cache.merged(&sessions, 2, TpoAnchor::Daily, step(), 10);
        assert_eq!(wide[0].val, Some(price(10)));
        assert_eq!(narrow[0].val, narrow[0].poc);
    }

    #[test]
    fn requested_merge_is_normalized_to_offered_choices() {
        assert_eq!(normalized_merge_sessions(0), 1);
        assert_eq!(normalized_merge_sessions(4), 3);
        assert_eq!(normalized_merge_sessions(9), 5);
        for choice in TPO_MERGE_CHOICES {
            assert_eq!(normalized_merge_sessions(choice), choice);
        }
    }

    #[test]
    fn loading_older_sessions_does_not_regroup_the_newer_ones() {
        let loaded: Vec<_> = (3..8)
            .map(|day| session(day * DAY, &[(10, &[0])], 1))
            .collect();
        let older: Vec<_> = (2..8)
            .map(|day| session(day * DAY, &[(10, &[0])], 1))
            .collect();
        let mut cache = TpoMergeCache::default();
        let before = cache.merged(&loaded, 2, TpoAnchor::Daily, step(), 70);
        let after = cache.merged(&older, 2, TpoAnchor::Daily, step(), 70);
        assert_eq!(&after[after.len() - 2..], &before[before.len() - 2..]);
    }

    #[test]
    fn a_coarsened_member_sets_the_composite_row_step() {
        // One session built on a step of 1, one too wide for it on a step of 5.
        let fine = session(0, &[(10, &[0]), (11, &[0, 1])], 2);
        let coarse = session(DAY, &[(10, &[0]), (15, &[0])], 1);
        let merged = merge_sessions(&[fine, coarse], step(), 70).expect("merge");
        let rows: Vec<(Price, usize)> = merged
            .rows
            .iter()
            .map(|row| (row.price, row.count()))
            .collect();
        // Periods 0 and 1 of the fine session count once each in the row at 10.
        assert_eq!(rows, vec![(price(10), 3), (price(15), 1)]);
    }

    #[test]
    fn calendar_ordinals_step_by_one_per_session() {
        // 2024-01-29, a Monday, and 2024-02-05.
        let monday = UnixMs::new(1_706_486_400_000);
        let next = UnixMs::new(1_706_486_400_000 + 7 * DAY);
        for anchor in TpoAnchor::ALL {
            let first = session_ordinal(anchor, monday);
            assert_eq!(
                session_ordinal(anchor, anchor.offset(anchor.floor(monday), 1)),
                first + 1
            );
        }
        assert_ne!(
            session_ordinal(TpoAnchor::Monthly, monday),
            session_ordinal(TpoAnchor::Monthly, next)
        );
    }
}
