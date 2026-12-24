//! Shape labels for finished TPO sessions. These describe what the profile looks
//! like, they are not trading signals.
//!
//! Rules, applied in this order to a session with status `Complete`:
//! 1. Double distribution: two or more separate TPO nodes. A node is a run of rows
//!    whose TPO count is at least [`NODE_MIN_PERCENT_OF_PEAK`] percent of the peak
//!    row, where gaps of fewer than [`NODE_SEPARATION_ROWS`] thin rows are bridged.
//!    Nodes holding less than [`NODE_MIN_SHARE_PERCENT`] percent of all TPOs are ignored.
//! 2. Trend: the initial balance spans less than [`TREND_IB_SHARE_PERCENT`] percent of
//!    the session range.
//! 3. Normal: otherwise.
//!
//! Sessions without an initial balance, with an empty range, or that are still
//! incomplete have no label.

use super::tpo::{TpoProfile, TpoProfileStatus, TpoRow};

/// A row is part of a node when its count reaches this share of the peak count.
pub const NODE_MIN_PERCENT_OF_PEAK: usize = 40;
/// This many consecutive thin rows end a node.
pub const NODE_SEPARATION_ROWS: usize = 2;
/// Nodes holding less than this share of all TPOs do not count.
pub const NODE_MIN_SHARE_PERCENT: usize = 10;
/// Initial balance narrower than this share of the range marks a trend session.
pub const TREND_IB_SHARE_PERCENT: i128 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistributionShape {
    Normal,
    Trend,
    DoubleDistribution,
}

impl DistributionShape {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Trend => "Trend",
            Self::DoubleDistribution => "Double distribution",
        }
    }
}

/// The shape label of a session, or `None` when the session cannot be labelled.
pub fn distribution_shape(profile: &TpoProfile) -> Option<DistributionShape> {
    if profile.status != TpoProfileStatus::Complete {
        return None;
    }
    let (Some(ib_high), Some(ib_low), Some(high), Some(low)) = (
        profile.initial_balance_high,
        profile.initial_balance_low,
        profile.session_high,
        profile.session_low,
    ) else {
        return None;
    };
    let range = i128::from(high.units) - i128::from(low.units);
    let initial_balance = i128::from(ib_high.units) - i128::from(ib_low.units);
    if range <= 0 || initial_balance < 0 {
        return None;
    }

    if tpo_node_count(&profile.rows) >= 2 {
        Some(DistributionShape::DoubleDistribution)
    } else if initial_balance * 100 < range * TREND_IB_SHARE_PERCENT {
        Some(DistributionShape::Trend)
    } else {
        Some(DistributionShape::Normal)
    }
}

/// Number of separate TPO nodes that hold a meaningful share of the profile.
pub fn tpo_node_count(rows: &[TpoRow]) -> usize {
    let counts = rows.iter().map(TpoRow::count).collect::<Vec<_>>();
    let total = counts.iter().sum::<usize>();
    let peak = counts.iter().copied().max().unwrap_or_default();
    if total == 0 || peak == 0 {
        return 0;
    }

    let mut nodes = Vec::new();
    let mut open: Option<usize> = None;
    let mut thin_run = 0;
    for &count in &counts {
        if count * 100 >= peak * NODE_MIN_PERCENT_OF_PEAK {
            match open {
                Some(total_so_far) if thin_run < NODE_SEPARATION_ROWS => {
                    open = Some(total_so_far + count);
                }
                _ => {
                    nodes.extend(open.take());
                    open = Some(count);
                }
            }
            thin_run = 0;
        } else {
            thin_run += 1;
            if thin_run >= NODE_SEPARATION_ROWS {
                nodes.extend(open.take());
            }
        }
    }
    nodes.extend(open);

    nodes
        .into_iter()
        .filter(|node| node * 100 >= total * NODE_MIN_SHARE_PERCENT)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::UnixMs;
    use exchange::unit::Price;

    fn price(value: i64) -> Price {
        Price::from_f64(value as f64)
    }

    /// One row per entry, priced upward from 100, holding that many TPOs.
    fn rows(counts: &[usize]) -> Vec<TpoRow> {
        counts
            .iter()
            .enumerate()
            .map(|(index, &count)| TpoRow {
                price: price(100 + index as i64),
                periods: (0..count as u16).collect(),
            })
            .collect()
    }

    fn session(
        counts: &[usize],
        initial_balance: Option<(i64, i64)>,
        status: TpoProfileStatus,
    ) -> TpoProfile {
        let rows = rows(counts);
        let last = 100 + counts.len().saturating_sub(1) as i64;
        TpoProfile {
            start: UnixMs::new(0),
            end: UnixMs::new(1),
            period_count: counts.iter().copied().max().unwrap_or_default(),
            rows,
            session_high: Some(price(last)),
            session_low: Some(price(100)),
            initial_balance_high: initial_balance.map(|(_, high)| price(high)),
            initial_balance_low: initial_balance.map(|(low, _)| price(low)),
            poc: None,
            vah: None,
            val: None,
            single_prints: Vec::new(),
            poor_highs: Vec::new(),
            poor_lows: Vec::new(),
            status,
        }
    }

    #[test]
    fn a_wide_initial_balance_is_a_normal_session() {
        // Range 100..=110, IB 102..=108 covers 60 percent of it.
        let profile = session(
            &[1, 2, 4, 6, 6, 4, 2, 1, 0, 0, 0],
            Some((102, 108)),
            TpoProfileStatus::Complete,
        );
        assert_eq!(
            distribution_shape(&profile),
            Some(DistributionShape::Normal)
        );
    }

    #[test]
    fn a_narrow_initial_balance_under_a_wide_range_is_a_trend_session() {
        // Range 100..=110, IB 100..=102 covers 20 percent of it.
        let profile = session(
            &[3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3],
            Some((100, 102)),
            TpoProfileStatus::Complete,
        );
        assert_eq!(distribution_shape(&profile), Some(DistributionShape::Trend));
    }

    #[test]
    fn two_separated_nodes_make_a_double_distribution() {
        let profile = session(
            &[1, 6, 8, 6, 1, 0, 0, 1, 7, 9, 7, 1],
            Some((102, 108)),
            TpoProfileStatus::Complete,
        );
        assert_eq!(
            distribution_shape(&profile),
            Some(DistributionShape::DoubleDistribution)
        );
        assert_eq!(tpo_node_count(&profile.rows), 2);
    }

    #[test]
    fn a_single_thin_row_between_peaks_does_not_split_the_nodes() {
        let profile = session(
            &[1, 6, 8, 6, 1, 7, 9, 7, 1],
            Some((102, 108)),
            TpoProfileStatus::Complete,
        );
        assert_eq!(tpo_node_count(&profile.rows), 1);
        assert_eq!(
            distribution_shape(&profile),
            Some(DistributionShape::Normal)
        );
    }

    #[test]
    fn a_secondary_peak_under_ten_percent_of_the_tpos_is_not_a_separate_node() {
        // The second peak holds 4 of 84 TPOs, so it does not count.
        let mut counts = vec![5, 10, 5, 0, 0, 0, 4];
        counts.extend([3; 20]);
        let profile = session(&counts, Some((102, 108)), TpoProfileStatus::Complete);
        assert_eq!(tpo_node_count(&profile.rows), 1);
        assert_ne!(
            distribution_shape(&profile),
            Some(DistributionShape::DoubleDistribution)
        );
    }

    #[test]
    fn sessions_without_a_complete_shape_have_no_label() {
        let counts = [1, 6, 8, 6, 1, 0, 0, 1, 7, 9, 7, 1];
        assert_eq!(
            distribution_shape(&session(
                &counts,
                Some((102, 108)),
                TpoProfileStatus::Developing
            )),
            None
        );
        assert_eq!(
            distribution_shape(&session(
                &counts,
                Some((102, 108)),
                TpoProfileStatus::Incomplete
            )),
            None
        );
        assert_eq!(
            distribution_shape(&session(&counts, None, TpoProfileStatus::Complete)),
            None
        );
    }

    #[test]
    fn an_empty_or_flat_session_has_no_nodes_and_no_range_label() {
        assert_eq!(tpo_node_count(&[]), 0);
        assert_eq!(tpo_node_count(&rows(&[0, 0, 0])), 0);
        let flat = TpoProfile {
            session_high: Some(price(100)),
            session_low: Some(price(100)),
            ..session(&[2, 2], Some((100, 100)), TpoProfileStatus::Complete)
        };
        assert_eq!(distribution_shape(&flat), None);
    }
}
