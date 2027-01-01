use exchange::UnixMs;
use exchange::unit::price::Price;
use exchange::unit::qty::Qty;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy)]
pub struct PointOfControl {
    pub price: Price,
    pub volume: Qty,
    pub status: NPoc,
}

impl Default for PointOfControl {
    fn default() -> Self {
        Self {
            price: Price::from_f32(0.0),
            volume: Qty::ZERO,
            status: NPoc::default(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum NPoc {
    #[default]
    None,
    Naked,
    Filled {
        at: PocFillAt,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PocFillAt {
    Time(UnixMs),
    TickBar(usize),
}

const NAKED_POC_LINE_END: UnixMs = UnixMs::new(u64::MAX);

/// Row with the most volume. Among equal rows the one nearest the middle of the
/// price range wins, and of two equally near rows the higher one. Empty rows never win.
pub(crate) fn busiest_row<V: Copy + Ord + Default>(
    rows: impl Iterator<Item = (Price, V)> + Clone,
) -> Option<(Price, V)> {
    let (low, high) = rows.clone().fold(None, |range, (price, _)| {
        let (low, high) = range.unwrap_or((price, price));
        Some((price.min(low), price.max(high)))
    })?;
    let twice_middle = i128::from(low.units) + i128::from(high.units);
    let distance = |price: Price| (i128::from(price.units) * 2 - twice_middle).abs();
    rows.filter(|(_, volume)| *volume > V::default()).max_by(
        |(left, left_volume), (right, right_volume)| {
            left_volume
                .cmp(right_volume)
                .then_with(|| distance(*right).cmp(&distance(*left)))
                .then_with(|| left.cmp(right))
        },
    )
}

pub(crate) trait PocProfile {
    fn price_range(&self) -> Option<(Price, Price)>;
    fn poc(&self) -> Option<PointOfControl>;
    fn set_poc_status(&mut self, status: NPoc);
}

#[derive(Default, Clone)]
pub(crate) struct NakedPocIndex<K> {
    by_price: BTreeMap<Price, BTreeSet<K>>,
}

impl<K: Ord> NakedPocIndex<K> {
    pub(crate) fn clear(&mut self) {
        self.by_price.clear();
    }

    pub(crate) fn insert(&mut self, price: Price, key: K) {
        self.by_price.entry(price).or_default().insert(key);
    }

    pub(crate) fn remove(&mut self, price: Price, key: &K) {
        if let Some(keys) = self.by_price.get_mut(&price) {
            keys.remove(key);
            if keys.is_empty() {
                self.by_price.remove(&price);
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.by_price.is_empty()
    }

    pub(crate) fn extend(&mut self, other: Self) {
        for (price, keys) in other.by_price {
            self.by_price.entry(price).or_default().extend(keys);
        }
    }

    pub(crate) fn take_touched(&mut self, low: Price, high: Price) -> Vec<K> {
        if low > high {
            return Vec::new();
        }
        let prices = self
            .by_price
            .range(low..=high)
            .map(|(&price, _)| price)
            .collect::<Vec<_>>();
        prices
            .into_iter()
            .filter_map(|price| self.by_price.remove(&price))
            .flatten()
            .collect()
    }
}

#[derive(Default, Clone)]
pub(crate) struct PocLineTracker {
    naked_pocs: NakedPocIndex<UnixMs>,
    poc_lines_by_end: BTreeMap<UnixMs, BTreeSet<UnixMs>>,
}

impl PocLineTracker {
    pub(crate) fn rebuild<P: PocProfile>(&mut self, profiles: &mut BTreeMap<UnixMs, P>) {
        self.naked_pocs.clear();
        self.poc_lines_by_end.clear();
        let starts = profiles.keys().copied().collect::<Vec<_>>();
        for profile in profiles.values_mut() {
            profile.set_poc_status(NPoc::None);
        }
        for start in starts {
            self.process_profile(profiles, start);
        }
    }

    pub(crate) fn process_profile<P: PocProfile>(
        &mut self,
        profiles: &mut BTreeMap<UnixMs, P>,
        start: UnixMs,
    ) {
        let Some((low, high)) = profiles.get(&start).and_then(PocProfile::price_range) else {
            return;
        };

        self.activate_previous_profile(profiles, start, low, high);

        for touched_start in self.naked_pocs.take_touched(low, high) {
            self.mark_poc_filled(profiles, touched_start, start);
        }

        if !profiles
            .range((std::ops::Bound::Excluded(start), std::ops::Bound::Unbounded))
            .any(|(_, profile)| profile.poc().is_some())
        {
            return;
        }

        let Some(poc_price) = profiles
            .get(&start)
            .and_then(|profile| profile.poc().map(|poc| poc.price))
        else {
            return;
        };
        self.mark_poc_naked(profiles, start, poc_price);
    }

    fn activate_previous_profile<P: PocProfile>(
        &mut self,
        profiles: &mut BTreeMap<UnixMs, P>,
        start: UnixMs,
        low: Price,
        high: Price,
    ) {
        let Some((previous_start, previous_poc)) = profiles
            .range(..start)
            .rev()
            .find_map(|(&start, profile)| profile.poc().map(|poc| (start, poc)))
        else {
            return;
        };
        if previous_poc.status != NPoc::None {
            return;
        }

        if low <= previous_poc.price && high >= previous_poc.price {
            self.mark_poc_filled(profiles, previous_start, start);
        } else {
            self.mark_poc_naked(profiles, previous_start, previous_poc.price);
        }
    }

    fn mark_poc_naked<P: PocProfile>(
        &mut self,
        profiles: &mut BTreeMap<UnixMs, P>,
        start: UnixMs,
        poc_price: Price,
    ) {
        if let Some(profile) = profiles.get_mut(&start) {
            profile.set_poc_status(NPoc::Naked);
        }
        self.naked_pocs.insert(poc_price, start);
        self.poc_lines_by_end
            .entry(NAKED_POC_LINE_END)
            .or_default()
            .insert(start);
    }

    fn mark_poc_filled<P: PocProfile>(
        &mut self,
        profiles: &mut BTreeMap<UnixMs, P>,
        start: UnixMs,
        at: UnixMs,
    ) {
        self.remove_poc_line(start, NAKED_POC_LINE_END);
        if let Some(profile) = profiles.get_mut(&start) {
            profile.set_poc_status(NPoc::Filled {
                at: PocFillAt::Time(at),
            });
        }
        self.poc_lines_by_end.entry(at).or_default().insert(start);
    }

    fn remove_poc_line(&mut self, start: UnixMs, end: UnixMs) {
        let mut remove_end = false;
        if let Some(starts) = self.poc_lines_by_end.get_mut(&end) {
            starts.remove(&start);
            remove_end = starts.is_empty();
        }
        if remove_end {
            self.poc_lines_by_end.remove(&end);
        }
    }

    /// Starts of profiles whose POC line is still visible: the line ends at or
    /// after `earliest` and its profile starts at or before `latest`.
    pub(crate) fn poc_line_starts(&self, earliest: UnixMs, latest: UnixMs) -> BTreeSet<UnixMs> {
        self.poc_lines_by_end
            .range(earliest..)
            .flat_map(|(_, starts)| starts.iter().copied())
            .filter(|&start| start <= latest)
            .collect()
    }

    pub(crate) fn visible_starts(
        &self,
        lookback_ms: u64,
        earliest: UnixMs,
        latest: UnixMs,
        profiles: &BTreeMap<UnixMs, impl PocProfile>,
    ) -> BTreeSet<UnixMs> {
        if earliest > latest {
            return BTreeSet::new();
        }

        let body_start = earliest.saturating_sub(lookback_ms);
        let mut visible_starts = profiles
            .range(body_start..=latest)
            .map(|(&start, _)| start)
            .collect::<BTreeSet<_>>();
        visible_starts.extend(self.poc_line_starts(earliest, latest));
        visible_starts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles_at(starts: &[u64]) -> BTreeMap<UnixMs, NoPoc> {
        starts
            .iter()
            .map(|&start| (UnixMs::new(start), NoPoc))
            .collect()
    }

    /// Profile with no POC: only the starts matter for these tests.
    struct NoPoc;

    impl PocProfile for NoPoc {
        fn price_range(
            &self,
        ) -> Option<(exchange::unit::price::Price, exchange::unit::price::Price)> {
            None
        }

        fn poc(&self) -> Option<PointOfControl> {
            None
        }

        fn set_poc_status(&mut self, _status: NPoc) {}
    }

    #[test]
    fn equal_rows_are_settled_by_the_middle_of_the_range() {
        let busiest = |volumes: &[u32]| {
            busiest_row(
                volumes
                    .iter()
                    .enumerate()
                    .map(|(index, volume)| (Price::from_f64(index as f64), *volume)),
            )
            .map(|(price, _)| price.to_f64())
        };
        assert_eq!(busiest(&[1, 5, 1, 1, 5]), Some(1.0));
        assert_eq!(busiest(&[5, 1, 5]), Some(2.0));
        assert_eq!(busiest(&[3, 3, 3]), Some(1.0));
        assert_eq!(busiest(&[0, 0]), None);
        assert_eq!(busiest(&[]), None);
    }

    #[test]
    fn earliest_after_latest_gives_no_starts() {
        let tracker = PocLineTracker::default();
        let profiles = profiles_at(&[1_000, 2_000]);
        let starts =
            tracker.visible_starts(10_000, UnixMs::new(5_000), UnixMs::new(4_000), &profiles);
        assert!(starts.is_empty());
    }

    #[test]
    fn look_back_includes_the_profile_started_before_the_range() {
        let tracker = PocLineTracker::default();
        let day = 86_400_000;
        let profiles = profiles_at(&[day, 2 * day]);
        // The range starts 23 h into day 1, so the day 1 profile is one hour before it.
        let earliest = UnixMs::new(day + 23 * 3_600_000);
        let latest = UnixMs::new(2 * day + 7_200_000);
        let starts = tracker.visible_starts(day, earliest, latest, &profiles);
        assert_eq!(
            starts.into_iter().collect::<Vec<_>>(),
            vec![UnixMs::new(day), UnixMs::new(2 * day)]
        );
        // A one hour look-back does not reach day 1.
        let starts = tracker.visible_starts(3_600_000, earliest, latest, &profiles);
        assert_eq!(
            starts.into_iter().collect::<Vec<_>>(),
            vec![UnixMs::new(2 * day)]
        );
    }
}
