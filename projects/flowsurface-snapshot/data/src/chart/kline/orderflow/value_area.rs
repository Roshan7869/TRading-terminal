//! Value area of the previous completed UTC session, cached per series.

use super::has_full_trades;
use crate::chart::Basis;
use crate::chart::kline::series::{KlineSeries, KlineSeriesPoint};
use crate::chart::kline::studies::volume_profile::{
    DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT, ProfileAccumulator, VolumeProfileAnchor,
    kline_volume_profile,
};
use exchange::unit::{Price, Qty};
use exchange::{Kline, Timeframe, UnixMs};
use std::cell::RefCell;
use std::collections::BTreeMap;

/// Sessions kept before the oldest is dropped.
const MAX_CACHED_SESSIONS: usize = 512;
/// Coarser bars give too few price samples for a session's value area.
const MAX_INTERVAL: Timeframe = Timeframe::H1;

/// High and low of a value area.
pub(super) type ValueArea = (Price, Price);

/// Bar count, volume, price step and, when built from trades, traded volume of
/// a cached area.
type Fingerprint = (usize, i64, i64, Option<i64>);

#[derive(Debug, Clone, Default)]
pub(crate) struct ValueAreaCache(RefCell<BTreeMap<UnixMs, (Fingerprint, Option<ValueArea>)>>);

/// Value area of the session before the one holding `time`.
///
/// `None` unless every bar of that session is loaded on a time basis, so a
/// partly received day never stands in for a whole one.
pub(super) fn previous_value_area(series: &KlineSeries, time: UnixMs) -> Option<ValueArea> {
    let Basis::Time(timeframe) = series.basis() else {
        return None;
    };
    if timeframe.to_milliseconds() > MAX_INTERVAL.to_milliseconds() {
        return None;
    }
    let anchor = VolumeProfileAnchor::Session;
    let current = anchor.floor(time);
    let start = anchor.offset(current, -1);
    if start >= current {
        return None;
    }
    let end = UnixMs::new(current.as_u64().checked_sub(1)?);
    let indices = series.time_index_range(start, end);
    let expected = Timeframe::D1.to_milliseconds() / timeframe.to_milliseconds();
    if indices.len() as u64 != expected {
        return None;
    }

    let klines = || {
        indices
            .clone()
            .filter_map(|index| series.point_at(index))
            .map(|point| *point.kline)
    };
    let step = series.tick_size();
    let volume = klines().fold(0i64, |sum, kline| {
        sum.saturating_add(kline.volume.total().units)
    });
    // Candles spread their volume evenly over their range, so trades are used
    // where every bar of the session has all of its own.
    let traded = indices
        .clone()
        .map(|index| fully_traded_units(&series.point_at(index)?))
        .try_fold(0i64, |sum, units| {
            units.map(|units| sum.saturating_add(units))
        });
    let fingerprint = (indices.len(), volume, step.units, traded);

    let cache = &series.value_areas().0;
    if let Some((cached, area)) = cache.borrow().get(&start)
        && *cached == fingerprint
    {
        return *area;
    }

    let profile = if traded.is_some() {
        let mut profile = ProfileAccumulator::new(step);
        for point in indices.clone().filter_map(|index| series.point_at(index)) {
            for (price, group) in &point.footprint.trades {
                profile.add_volume_with_unknown(
                    *price,
                    group.buy_qty,
                    group.sell_qty,
                    group.unknown_qty,
                );
            }
        }
        profile.finish()
    } else {
        let bars: Vec<Kline> = klines().collect();
        kline_volume_profile(&bars, start, current, step)
    };
    let area = profile
        .and_then(|profile| profile.value_area(DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT))
        .map(|area| (area.vah, area.val));
    let mut cache = cache.borrow_mut();
    cache.insert(start, (fingerprint, area));
    while cache.len() > MAX_CACHED_SESSIONS {
        cache.pop_first();
    }
    area
}

/// Volume of a bar's own trades, or `None` if some of them are missing.
fn fully_traded_units(point: &KlineSeriesPoint<'_>) -> Option<i64> {
    let volume = point.kline.volume.total();
    if volume == Qty::ZERO {
        return Some(0);
    }
    has_full_trades(point).then(|| point.bar_delta_summary().total_qty.units)
}
