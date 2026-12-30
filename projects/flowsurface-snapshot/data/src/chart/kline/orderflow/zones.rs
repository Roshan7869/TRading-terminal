//! Price zones opened by absorption and exhaustion signals.

use super::{BarEdge, BarFlow, OrderFlowSignal, OrderFlowSignalKind};
use exchange::unit::Price;

/// Bars after the origin within which a zone can be confirmed.
const CONFIRM_BARS: usize = 5;
/// Bars after which a zone that was not closed through expires.
pub(super) const EXPIRY_BARS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneState {
    Open,
    /// Price closed beyond the opposite end of the origin bar.
    Confirmed,
    /// Price closed through the zone.
    Invalidated,
    Expired,
}

/// The outer quarter of the signal's bar, followed forward over closed bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderFlowZone {
    pub origin: usize,
    pub edge: BarEdge,
    pub kind: OrderFlowSignalKind,
    pub top: Price,
    pub bottom: Price,
    pub confirmed_at: Option<usize>,
    /// The bar at which the zone was invalidated or expired.
    pub end: Option<usize>,
    pub state: ZoneState,
}

/// Zones of the absorption and exhaustion `signals`, which index into `bars`.
/// Signals sharing a bar and edge open one zone.
pub(super) fn zones_in(bars: &[BarFlow], signals: &[OrderFlowSignal]) -> Vec<OrderFlowZone> {
    let mut zones: Vec<OrderFlowZone> = Vec::new();
    for signal in signals {
        if !matches!(
            signal.kind,
            OrderFlowSignalKind::Absorption | OrderFlowSignalKind::Exhaustion
        ) || zones
            .last()
            .is_some_and(|zone| (zone.origin, zone.edge) == (signal.index, signal.edge))
        {
            continue;
        }
        if let Some(zone) = follow(bars, signal) {
            zones.push(zone);
        }
    }
    zones
}

fn follow(bars: &[BarFlow], signal: &OrderFlowSignal) -> Option<OrderFlowZone> {
    let bar = bars.get(signal.index)?;
    let high = i128::from(bar.high.units);
    let low = i128::from(bar.low.units);
    let quarter = (high - low) / 4;
    let (top, bottom) = match signal.edge {
        BarEdge::High => (
            bar.high,
            Price::from_units(i64::try_from(high - quarter).ok()?),
        ),
        BarEdge::Low => (
            Price::from_units(i64::try_from(low + quarter).ok()?),
            bar.low,
        ),
    };
    let mut zone = OrderFlowZone {
        origin: signal.index,
        edge: signal.edge,
        kind: signal.kind,
        top,
        bottom,
        confirmed_at: None,
        end: None,
        state: ZoneState::Open,
    };

    for (index, later) in bars
        .iter()
        .enumerate()
        .skip(signal.index + 1)
        .take(EXPIRY_BARS)
    {
        let (through, away) = match signal.edge {
            BarEdge::High => (later.close > top, later.close < bar.low),
            BarEdge::Low => (later.close < bottom, later.close > bar.high),
        };
        if through {
            zone.end = Some(index);
            zone.state = ZoneState::Invalidated;
            return Some(zone);
        }
        let age = index - signal.index;
        if away && zone.confirmed_at.is_none() && age <= CONFIRM_BARS {
            zone.confirmed_at = Some(index);
            zone.state = ZoneState::Confirmed;
        }
        if age == EXPIRY_BARS {
            zone.end = Some(index);
            zone.state = ZoneState::Expired;
        }
    }
    Some(zone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(high: f64, low: f64, close: f64) -> BarFlow {
        BarFlow {
            high: Price::from_f64(high),
            low: Price::from_f64(low),
            close: Price::from_f64(close),
            volume: 100.0,
            delta: Some(0.0),
            profile: None,
            value_area: None,
        }
    }

    fn signal(edge: BarEdge) -> OrderFlowSignal {
        OrderFlowSignal {
            index: 0,
            kind: OrderFlowSignalKind::Absorption,
            edge,
        }
    }

    fn zone(edge: BarEdge, closes: &[f64]) -> OrderFlowZone {
        let mut bars = vec![bar(108.0, 100.0, 104.0)];
        bars.extend(closes.iter().map(|&close| bar(close, close, close)));
        zones_in(&bars, &[signal(edge)])[0]
    }

    #[test]
    fn zone_covers_the_outer_quarter_of_its_bar() {
        let high = zone(BarEdge::High, &[]);
        assert_eq!(
            (high.bottom, high.top),
            (Price::from_f64(106.0), Price::from_f64(108.0))
        );
        let low = zone(BarEdge::Low, &[]);
        assert_eq!(
            (low.bottom, low.top),
            (Price::from_f64(100.0), Price::from_f64(102.0))
        );
    }

    #[test]
    fn confirmation_needs_a_close_beyond_the_other_end_within_five_bars() {
        let confirmed = zone(BarEdge::High, &[104.0, 99.0]);
        assert_eq!(confirmed.state, ZoneState::Confirmed);
        assert_eq!(confirmed.confirmed_at, Some(2));

        // At the far end of the bar is not beyond it.
        assert_eq!(zone(BarEdge::High, &[100.0]).state, ZoneState::Open);
        let late = zone(BarEdge::High, &[104.0, 104.0, 104.0, 104.0, 104.0, 99.0]);
        assert_eq!(late.state, ZoneState::Open);
        assert_eq!(zone(BarEdge::Low, &[109.0]).confirmed_at, Some(1));
    }

    #[test]
    fn a_close_through_the_zone_ends_it_even_after_confirmation() {
        let through = zone(BarEdge::High, &[99.0, 109.0, 99.0]);
        assert_eq!(through.state, ZoneState::Invalidated);
        assert_eq!((through.confirmed_at, through.end), (Some(1), Some(2)));
        assert_eq!(zone(BarEdge::High, &[108.0]).state, ZoneState::Open);
        assert_eq!(zone(BarEdge::Low, &[99.0]).state, ZoneState::Invalidated);
    }

    #[test]
    fn zone_expires_after_fifty_bars() {
        let open = zone(BarEdge::High, &[104.0; 49]);
        assert_eq!((open.state, open.end), (ZoneState::Open, None));
        let expired = zone(BarEdge::High, &[104.0; 60]);
        assert_eq!((expired.state, expired.end), (ZoneState::Expired, Some(50)));
    }

    #[test]
    fn other_signals_open_no_zone_and_a_bar_edge_opens_one() {
        let bars = [bar(108.0, 100.0, 104.0)];
        let sweep = OrderFlowSignal {
            kind: OrderFlowSignalKind::Sweep,
            ..signal(BarEdge::High)
        };
        assert!(zones_in(&bars, &[sweep]).is_empty());
        let exhaustion = OrderFlowSignal {
            kind: OrderFlowSignalKind::Exhaustion,
            ..signal(BarEdge::High)
        };
        assert_eq!(
            zones_in(&bars, &[signal(BarEdge::High), exhaustion]).len(),
            1
        );
    }
}
