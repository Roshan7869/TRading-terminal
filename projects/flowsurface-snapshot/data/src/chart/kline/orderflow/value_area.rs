//! Value area of the previous completed UTC session, cached per series.

use crate::chart::Basis;
use crate::chart::kline::series::KlineSeries;
use crate::chart::kline::studies::volume_profile::{
    DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT, VolumeProfileAnchor, kline_volume_profile,
};
use exchange::unit::Price;
use exchange::{Kline, Timeframe, UnixMs};
use std::cell::RefCell;
use std::collections::BTreeMap;

/// Sessions kept before the oldest is dropped.
const MAX_CACHED_SESSIONS: usize = 512;
/// Coarser bars give too few price samples for a session's value area.
const MAX_INTERVAL: Timeframe = Timeframe::H1;

/// High and low of a value area.
pub(super) type ValueArea = (Price, Price);

/// Bar count, volume and price step a cached area was built from.
type Fingerprint = (usize, i64, i64);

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
    let fingerprint = (indices.len(), volume, step.units);

    let cache = &series.value_areas().0;
    if let Some((cached, area)) = cache.borrow().get(&start)
        && *cached == fingerprint
    {
        return *area;
    }

    let bars: Vec<Kline> = klines().collect();
    let area = kline_volume_profile(&bars, start, current, step)
        .and_then(|profile| profile.value_area(DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT))
        .map(|area| (area.vah, area.val));
    let mut cache = cache.borrow_mut();
    cache.insert(start, (fingerprint, area));
    while cache.len() > MAX_CACHED_SESSIONS {
        cache.pop_first();
    }
    area
}
