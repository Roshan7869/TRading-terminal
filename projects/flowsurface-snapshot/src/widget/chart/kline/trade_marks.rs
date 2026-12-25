//! Research trade marks on a candlestick plot: a triangle at each entry, a square
//! (or an x when the trade left at its open) at each exit, and a line between them.
//!
//! Positions use the same time-to-x and price-to-y mapping as saved drawings, so
//! percent, log and inverted scales place marks where a drawing at that time and
//! price would sit.

use super::painting::PaintInputs;
use super::scene::Scene;
use data::research::TradeDirection;
use data::research::trade_marks::{TradeMark, TradeMarks};
use exchange::UnixMs;
use iced::theme::palette::Extended;
use iced::widget::canvas;
use iced::{Point, Rectangle, Size};

/// Closer marks than this (in logical pixels) keep only their entry triangle.
const MIN_SPACING_PX: f32 = 6.0;
const ENTRY_HALF_PX: f32 = 4.0;
const EXIT_HALF_PX: f32 = 3.0;
const LINE_WIDTH_PX: f32 = 1.0;
const EXIT_X_WIDTH_PX: f32 = 1.5;

/// Widget-local position of `price` at `time`, as a drawing anchor would map it.
fn mark_point(scene: &Scene, time: UnixMs, price: f64) -> Option<Point> {
    let x_unit = scene.x_unit_for_time(time)?;
    let plot = scene.plot_rect();
    let x = plot.x + scene.map_x_plot_f32(x_unit as f32);
    let y = plot.y + scene.map_primary_plot_with_anchor_f32(price as f32, scene.primary.anchor);
    (x.is_finite() && y.is_finite()).then_some(Point::new(x, y))
}

/// Paints the marks that intersect the visible window. Only marks found by the
/// binary search are touched, so the cost follows what is on screen.
pub(super) fn fill_trade_marks(
    frame: &mut PaintInputs,
    scene: &Scene,
    marks: &TradeMarks,
    palette: &Extended,
) {
    let (Some(from), Some(to)) = (
        scene.time_for_x_unit(scene.x.min_unit),
        scene.time_for_x_unit(scene.x.max_unit),
    ) else {
        return;
    };
    let visible = marks.candidates_between(from, to);
    let position = |mark: &TradeMark| mark_point(scene, mark.entry_time, mark.entry_price);

    // Prices scrolled off the price panel must not spill onto indicator panels.
    let plot = scene.plot_rect();
    let price_panel = scene.primary_plot();
    let bounds = Rectangle {
        x: plot.x + price_panel.x,
        y: plot.y + price_panel.y,
        ..*price_panel
    };
    frame.with_clip(bounds, |frame| {
        for (index, mark) in visible.iter().enumerate() {
            if mark.exit_time < from {
                continue;
            }
            let Some(entry) = position(mark) else {
                continue;
            };
            let close_to_next = visible
                .get(index + 1)
                .and_then(position)
                .is_some_and(|next| next.x - entry.x < MIN_SPACING_PX);
            let close_to_previous = index
                .checked_sub(1)
                .and_then(|previous| visible.get(previous))
                .and_then(position)
                .is_some_and(|previous| entry.x - previous.x < MIN_SPACING_PX);
            let color = if mark.net_bps > 0.0 {
                palette.success.base.color
            } else {
                palette.danger.base.color
            };

            // Crowded marks keep only their entry, so the chart stays readable.
            let crowded = close_to_next || close_to_previous;
            let exit = if crowded {
                None
            } else {
                mark_point(scene, mark.exit_time, mark.exit_price)
            };
            if let Some(exit) = exit {
                let line = canvas::Path::line(entry, exit);
                frame.stroke(
                    &line,
                    canvas::Stroke::default()
                        .with_color(color)
                        .with_width(LINE_WIDTH_PX),
                );
                fill_exit(frame, exit, mark, color);
            }
            fill_entry(frame, entry, mark.direction, color);
        }
    });
}

/// Triangle with its tip on the entry price: up for a long, down for a short.
fn fill_entry(frame: &mut PaintInputs, at: Point, direction: TradeDirection, color: iced::Color) {
    let base_y = match direction {
        TradeDirection::Long => at.y + 2.0 * ENTRY_HALF_PX,
        TradeDirection::Short => at.y - 2.0 * ENTRY_HALF_PX,
    };
    let path = canvas::Path::new(|builder| {
        builder.move_to(at);
        builder.line_to(Point::new(at.x - ENTRY_HALF_PX, base_y));
        builder.line_to(Point::new(at.x + ENTRY_HALF_PX, base_y));
        builder.close();
    });
    frame.fill(&path, color);
}

/// An x when the trade was closed at the open of its exit bar, otherwise a square.
fn fill_exit(frame: &mut PaintInputs, at: Point, mark: &TradeMark, color: iced::Color) {
    if mark.exit_at_open {
        let cross = canvas::Path::new(|builder| {
            builder.move_to(Point::new(at.x - EXIT_HALF_PX, at.y - EXIT_HALF_PX));
            builder.line_to(Point::new(at.x + EXIT_HALF_PX, at.y + EXIT_HALF_PX));
            builder.move_to(Point::new(at.x + EXIT_HALF_PX, at.y - EXIT_HALF_PX));
            builder.line_to(Point::new(at.x - EXIT_HALF_PX, at.y + EXIT_HALF_PX));
        });
        frame.stroke(
            &cross,
            canvas::Stroke::default()
                .with_color(color)
                .with_width(EXIT_X_WIDTH_PX),
        );
    } else {
        frame.fill_rectangle(
            Point::new(at.x - EXIT_HALF_PX, at.y - EXIT_HALF_PX),
            Size::new(2.0 * EXIT_HALF_PX, 2.0 * EXIT_HALF_PX),
            color,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widget::chart::kline::{
        composition::{ChartComposition, MarkKind, PanelScaleMode},
        drawing::{DrawingAnchor, DrawingSnapshot, DrawingTool, DrawingView, DrawingX},
        interaction::LayerContext,
        layout::{PanelLayoutTree, build_panel_stack},
        scene::{ChartCoordinates, PanelDomainState, PrimaryScale, SceneInteraction, XViewport},
    };
    use data::UserTimezone;
    use data::chart::Basis;
    use data::chart::kline::SeriesColor;
    use data::chart::kline::series::KlineSeries;
    use data::chart::kline::viewport::{HorizontalWorld, PanelValueScale, XAxis, YUnitRange};
    use exchange::adapter::Exchange;
    use exchange::unit::{MinTicksize, PriceStep, Qty};
    use exchange::{Kline, Ticker, TickerInfo, Timeframe, UnixMs, Volume};
    use iced::Size;
    use iced::advanced::Layout;
    use iced::advanced::layout::Node;

    fn layout_tree(plot_width: f32, plot_height: f32) -> PanelLayoutTree {
        let y_axis_width = 60.0;
        let x_axis_height = 24.0;
        let stack = build_panel_stack(1, &[], Size::new(plot_width, plot_height), 0.0);
        let y_axis = Node::new(Size::new(y_axis_width, plot_height))
            .move_to(iced::Point::new(plot_width, 0.0));
        let row = Node::with_children(
            Size::new(plot_width + y_axis_width, plot_height),
            vec![stack, y_axis],
        );
        let x_axis = Node::new(Size::new(plot_width + y_axis_width, x_axis_height))
            .move_to(iced::Point::new(0.0, plot_height));
        let root = Node::with_children(
            Size::new(plot_width + y_axis_width, plot_height + x_axis_height),
            vec![row, x_axis],
        );
        PanelLayoutTree::from_layout(
            Layout::new(&root),
            &ChartComposition::prototype_kline().panels,
        )
        .expect("test panel layout tree")
    }

    fn series() -> Vec<KlineSeries> {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let step = PriceStep::from(MinTicksize::new(0));
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, step);
        let klines: Vec<Kline> = (0..40)
            .map(|i| {
                Kline::new(
                    UnixMs::new(60_000 * (i + 1)),
                    100.0,
                    103.0,
                    99.0,
                    102.0,
                    Volume::TotalOnly(Qty::from_f64(125.0)),
                    ticker_info.min_ticksize,
                )
            })
            .collect();
        series.insert_klines(&klines, basis);
        vec![series]
    }

    /// A scene over `series()` with the primary scale in absolute mode.
    fn scene(series: &[KlineSeries]) -> Scene {
        let basis = Basis::Time(Timeframe::M1);
        let x_axis = XAxis::for_series(basis, series).expect("x axis");
        let bounds = x_axis.data_bounds(series).expect("data bounds");
        let hw = HorizontalWorld::new(8.0, 0.0);
        let (min_unit, max_unit, right_x_unit) = hw.visible_window(bounds, 600.0);
        let world = hw.axis_at_right_unit(right_x_unit);
        let bar_units = std::sync::Arc::from(
            series
                .iter()
                .map(|s| s.bar_unit_window(x_axis, min_unit, max_unit))
                .collect::<Vec<_>>(),
        );
        let value_scale = PanelValueScale::new(None, Some(series[0].ticker_info));
        let y_range = YUnitRange::new(
            value_scale.value_to_unit_f32(95.0),
            value_scale.value_to_unit_f32(110.0),
        );
        Scene {
            layout: layout_tree(600.0, 300.0),
            x: XViewport {
                axis: x_axis,
                world,
                fractional_offset: right_x_unit - max_unit as f32,
                min_unit,
                max_unit,
            },
            bar_units,
            primary: PrimaryScale {
                panel_index: 0,
                domain: PanelDomainState::new(y_range),
                display_domain_override: None,
                value_scale,
                mark: MarkKind::Candle,
                mode: PanelScaleMode::Absolute,
                inverted: false,
                anchor: None,
                value_step: Some(1.0),
                value_decimals: Some(0),
                series_percent_anchors: vec![None],
            },
            indicator_panels: Vec::new(),
            chrome: Default::default(),
            interaction: SceneInteraction::default(),
        }
    }

    #[test]
    fn a_mark_lands_on_the_same_pixel_as_a_drawing_at_its_time_and_price() {
        let series = series();
        let scene = scene(&series);
        let composition = ChartComposition::prototype_kline();
        let coordinates = ChartCoordinates {
            series: &series,
            composition: &composition,
            basis: Basis::Time(Timeframe::M1),
            timezone: UserTimezone::Utc,
        };
        let value_scale = coordinates.panel_value_scale(0);
        let snapshot = DrawingSnapshot::new(DrawingTool::Cursor, false, &[], &[], None, None);
        let view = DrawingView::new(
            snapshot,
            LayerContext {
                scene: &scene,
                coordinates,
                modifiers: iced::keyboard::Modifiers::empty(),
                position: None,
            },
        );
        let panel_id = composition.panels[0].id;

        let time = UnixMs::new(60_000 * 20);
        // Drawings snap prices to the tick grid, so the prices are on it.
        for price in [99.0_f64, 101.0, 104.0] {
            let anchor = DrawingAnchor {
                panel_id,
                x: DrawingX::Time(time),
                y_unit: value_scale.value_to_unit_f32(price as f32),
            };
            let drawing = view.anchor_to_overlay_point(anchor).expect("drawing point");
            let mark = mark_point(&scene, time, price).expect("mark point");
            assert!((drawing.x - mark.x).abs() < 1e-3, "x {drawing:?} {mark:?}");
            assert!((drawing.y - mark.y).abs() < 1e-3, "y {drawing:?} {mark:?}");
        }
    }
}
