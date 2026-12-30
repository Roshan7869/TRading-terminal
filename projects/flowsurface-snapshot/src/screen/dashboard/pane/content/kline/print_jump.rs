//! Bringing a print picked on a linked tape into view, and marking it briefly.

use super::*;
use data::chart::kline::viewport::TickIndex;
use std::time::Duration;

const MARK_DURATION: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub(super) struct PrintMark {
    instrument: InstrumentId,
    time: UnixMs,
    price: Price,
    set_at: Instant,
}

/// Crosshair over the marked print. Non-interactive.
struct PrintMarkOverlay {
    /// Distance of the bar centre from the plot's right edge.
    from_right: f32,
    band: ScannerZoneBand,
    plot_width: f32,
}

impl canvas::Program<Message> for PrintMarkOverlay {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        theme: &iced::Theme,
        bounds: iced::Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> Vec<canvas::Geometry<iced::Renderer>> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let color = theme.extended_palette().warning.base.color;
        let stroke = Stroke::default().with_color(color).with_width(1.5);
        let width = self.plot_width.min(bounds.width);
        let x = self.plot_width - self.from_right;
        let (y, _) = self.band.y_range(bounds.height);

        if x >= 0.0 && x <= width {
            let height = self.band.plot_height.unwrap_or(bounds.height);
            frame.stroke(
                &Path::line(iced::Point::new(x, 0.0), iced::Point::new(x, height)),
                stroke,
            );
            frame.stroke(&Path::circle(iced::Point::new(x, y), 6.0), stroke);
        }
        frame.stroke(
            &Path::line(iced::Point::new(0.0, y), iced::Point::new(width, y)),
            stroke,
        );
        vec![frame.into_geometry()]
    }
}

impl KlineChart {
    /// Whether this chart shows `instrument`.
    pub fn carries_instrument(&self, instrument: InstrumentId) -> bool {
        self.data
            .series()
            .iter()
            .any(|series| series.ticker_info.instrument_id() == instrument)
    }

    /// Horizontal unit of the bar holding the print, if that bar is loaded.
    fn print_unit(&self, instrument: InstrumentId, time: UnixMs) -> Option<(XAxis, i64)> {
        let series = self.data.series();
        let entry = series
            .iter()
            .find(|series| series.ticker_info.instrument_id() == instrument)?;
        let axis = XAxis::for_series(self.basis, series)?;

        let unit = match self.basis {
            Basis::Time(timeframe) => {
                let bar = time.floor_to(timeframe);
                if entry.time_index_range(bar, bar).is_empty() {
                    return None;
                }
                axis.unit_from_time(bar)
            }
            Basis::Tick(_) | Basis::Bar(_) => {
                let index = entry
                    .raw_trades()
                    .iter()
                    .rposition(|trade| trade.time == time)?;
                let bar = entry.trade_bar_of_trade(entry.raw_trade_base() + index);
                let from_latest = entry.point_count().checked_sub(bar + 1)?;
                axis.unit_from_tick(TickIndex::from_u64(from_latest as u64))
            }
        };
        Some((axis, unit))
    }

    /// Centres the chart on the print and marks it. `false`, changing nothing,
    /// when its bar is not loaded.
    pub fn jump_to_print(&mut self, instrument: InstrumentId, time: UnixMs, price: Price) -> bool {
        let Some((axis, unit)) = self.print_unit(instrument, time) else {
            return false;
        };
        let Some((_, latest)) = axis.data_bounds(self.data.series()) else {
            return false;
        };
        let spacing = self.viewport.horizontal_world.spacing();
        let visible = self.viewport.plot_width.unwrap_or_default() / spacing;
        self.viewport
            .mark_manual_offset((unit - latest) as f32 + visible * 0.5);
        // Autoscale keeps the print's price on screen.
        self.viewport.primary.reset();

        self.print_mark = Some(PrintMark {
            instrument,
            time,
            price,
            set_at: Instant::now(),
        });
        self.render_invalidation.invalidate();
        true
    }

    pub(super) fn expire_print_mark(&mut self) {
        if self
            .print_mark
            .is_some_and(|mark| mark.set_at.elapsed() >= MARK_DURATION)
        {
            self.print_mark = None;
            self.render_invalidation.invalidate();
        }
    }

    pub(super) fn print_mark_overlay<'a>(&self) -> Option<iced::Element<'a, Message>> {
        let mark = self
            .print_mark
            .filter(|mark| mark.set_at.elapsed() < MARK_DURATION)?;
        let plot_width = self.viewport.plot_width?;
        let (axis, unit) = self.print_unit(mark.instrument, mark.time)?;
        let (_, latest) = axis.data_bounds(self.data.series())?;
        let world = self.viewport.horizontal_world;
        let right_unit = latest as f32 + world.offset();
        let x = world
            .axis_at_right_unit(right_unit)
            .world_to_screen(unit as f32, plot_width);

        let (min_display, max_display, scale_mode, anchor, log_scale_enabled) = self
            .scanner_highlight_display_domain(&ZoneHighlight {
                zone_id: "print-mark".to_string(),
                instrument: mark.instrument,
                timeframe: Timeframe::M5,
                lower: mark.price,
                upper: mark.price,
            })?;
        let overlay = PrintMarkOverlay {
            from_right: plot_width - x,
            band: ScannerZoneBand {
                lower: mark.price.to_f64(),
                upper: mark.price.to_f64(),
                min_display,
                max_display,
                scale_mode,
                anchor,
                log_scale_enabled,
                inverted: self.viewport.primary_scale_inverted,
                plot_height: self.viewport.plot_height,
            },
            plot_width,
        };
        Some(
            Canvas::new(overlay)
                .width(iced::Length::Fill)
                .height(iced::Length::Fill)
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{Ticker, adapter::Exchange};

    fn chart() -> (KlineChart, InstrumentId) {
        let info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        (
            KlineChart::new(Basis::Time(Timeframe::M1), &[info]),
            info.instrument_id(),
        )
    }

    #[test]
    fn jumping_needs_the_bar_to_be_loaded() {
        let (mut chart, instrument) = chart();
        let price = Price::from_f64(100.0);
        assert!(!chart.jump_to_print(instrument, UnixMs::new(600_000), price));

        let bars: Vec<_> = (0..100)
            .map(|minute| exchange::Kline {
                time: UnixMs::new(minute * 60_000),
                open: price,
                high: price,
                low: price,
                close: price,
                volume: exchange::Volume::empty_total(),
            })
            .collect();
        let ticker_info = chart.base_ticker_info();
        chart.apply_data(DataUpdate::HistoricalKlines {
            timeframe: Timeframe::M1,
            ticker_info,
            klines: &bars,
            is_batches_done: true,
            has_data: true,
            req_id: None,
        });
        assert!(!chart.jump_to_print(instrument, UnixMs::new(100 * 60_000), price));
        assert!(chart.print_mark.is_none());

        assert!(chart.jump_to_print(instrument, UnixMs::new(10 * 60_000 + 5), price));
        assert!(chart.viewport.horizontal_world.offset() < -80.0);
        assert!(chart.print_mark.is_some());
    }
}
