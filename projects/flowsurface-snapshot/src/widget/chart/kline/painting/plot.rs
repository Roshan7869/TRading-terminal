use super::marks::{MarkRenderer, candlestick_widths};
use super::{CanvasLayer, PaintInputs, PixelGeometry};
use crate::widget::chart::kline::{
    composition::{LayerDataKind, MarkKind, PanelPresentation},
    footprint::{FOOTPRINT_MIN_COLUMN_WIDTH_PX, FootprintRenderer},
    interaction::LayerContext,
    presentation::IndicatorView,
    scene::{ChartCoordinates, Scene},
    studies::{LayerPaintPhase, StudyObjects, StudyStates},
};
use data::config::theme::ACCENT_COUNT;
use iced::keyboard;
use iced::theme::palette::Extended;
use rustc_hash::FxHashSet;

// Explicitly enabled only in debug builds. The worker performs all filesystem I/O;
// removing the snapshot file requests another capture on the next paint.
#[cfg(debug_assertions)]
fn capture_parity_snapshot(coordinates: ChartCoordinates<'_>) {
    use std::sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static PENDING: AtomicBool = AtomicBool::new(false);
    type Snapshot = (Vec<exchange::Kline>, exchange::SizeUnit, u128);
    static SENDER: OnceLock<Option<mpsc::SyncSender<Snapshot>>> = OnceLock::new();
    let sender = SENDER.get_or_init(|| {
        let path = std::path::PathBuf::from(std::env::var_os("FLOWSURFACE_PARITY_SNAPSHOT")?);
        if !path.is_absolute() { return None; }
        let (sender, receiver) = mpsc::sync_channel::<Snapshot>(1);
        std::thread::spawn(move || loop {
            if !path.exists() {
                PENDING.store(true, Ordering::Relaxed);
            }
            if let Ok((bars, volume_unit, captured_ms)) = receiver.recv_timeout(Duration::from_secs(1)) {
                use std::io::Write;
                let tmp = path.with_extension(format!("{}.part", uuid::Uuid::new_v4()));
                let Ok(mut file) = std::fs::File::create_new(&tmp) else { continue };
                let rows: Vec<_> = bars.iter().map(|bar| serde_json::json!({
                    "time_ms": bar.time.as_u64(), "open_atoms": bar.open.units,
                    "high_atoms": bar.high.units, "low_atoms": bar.low.units,
                    "close_atoms": bar.close.units, "volume_atoms": bar.volume.total().units,
                    "buy_available": bar.volume.buy_qty().is_some(),
                    "sell_available": bar.volume.sell_qty().is_some()
                })).collect();
                let json = serde_json::json!({"symbol":"BTCUSDT", "exchange":"BybitLinear", "timeframe":"1m", "captured_ms":captured_ms, "volume_unit": format!("{:?}", volume_unit), "bars":rows});
                let result = writeln!(file, "{json}").and_then(|_| file.flush());
                drop(file);
                if let Err(error) = result.and_then(|_| std::fs::hard_link(&tmp, &path)) {
                    log::warn!("Parity snapshot failed: {error}");
                }
                let _ = std::fs::remove_file(tmp);
            }
        });
        Some(sender)
    });
    let Some(sender) = sender else { return };
    if !PENDING.load(Ordering::Relaxed)
        || coordinates.basis != data::chart::Basis::Time(exchange::Timeframe::M1)
    {
        return;
    }
    let Some(series) = coordinates.series.first() else {
        return;
    };
    if series.ticker_info.exchange() != exchange::adapter::Exchange::BybitLinear
        || series.ticker_info.ticker.to_full_symbol_and_type().0 != "BTCUSDT"
    {
        return;
    }
    let count = series.point_count();
    if count < 20 {
        return;
    }
    let bars: Vec<_> = (count.saturating_sub(60)..count)
        .filter_map(|index| series.point_at(index).map(|point| *point.kline))
        .collect();
    if sender
        .try_send((
            bars,
            exchange::unit::qty::volume_size_unit(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        ))
        .is_ok()
    {
        PENDING.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrimaryPlotDetail {
    CandleOnly,
    Footprint,
}

fn primary_plot_detail(trade_data_enabled: bool, spacing_px: f32) -> PrimaryPlotDetail {
    if trade_data_enabled && spacing_px >= FOOTPRINT_MIN_COLUMN_WIDTH_PX {
        PrimaryPlotDetail::Footprint
    } else {
        PrimaryPlotDetail::CandleOnly
    }
}

pub struct PlotRenderer<'a> {
    pub coordinates: ChartCoordinates<'a>,
    pub indicators: IndicatorView<'a>,
    pub footprints: FootprintRenderer<'a>,
    pub study_objects: &'a StudyObjects<'a>,
    pub trade_data_enabled: bool,
}

impl PlotRenderer<'_> {
    pub fn paint(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        layers: &StudyStates,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
        layer: CanvasLayer,
    ) {
        #[cfg(debug_assertions)]
        if layer == CanvasLayer::PlotUnderlay {
            capture_parity_snapshot(self.coordinates);
        }
        let context = LayerContext {
            scene,
            coordinates: self.coordinates,
            position: None,
            modifiers: keyboard::Modifiers::empty(),
        };
        let marks = MarkRenderer {
            indicators: self.indicators,
            scene,
            palette,
            generated_accents,
            pixels,
        };
        let primary_plot_detail =
            primary_plot_detail(self.trade_data_enabled, scene.logical_bar_spacing());
        let (indicator_width_phys, _) = candlestick_widths(scene.logical_bar_spacing(), pixels);

        if layer == CanvasLayer::PlotUnderlay {
            for indicator_panel in &scene.indicator_panels {
                if matches!(indicator_panel.presentation, PanelPresentation::Table) {
                    marks.fill_table_panel(frame, indicator_panel);
                } else {
                    marks.fill_indicator_panel_background(frame, indicator_panel);
                }
            }
            marks.fill_primary_overlay_backgrounds(frame);

            for indicator_panel in &scene.indicator_panels {
                if self
                    .indicators
                    .panel_indicator_value_ids(indicator_panel.panel_index)
                    .iter()
                    .all(|value_id| self.indicators.indicator_is_unavailable(Some(*value_id)))
                {
                    continue;
                }

                let Some(panel_plot) = scene
                    .layout
                    .panel(indicator_panel.panel_index)
                    .map(|panel| panel.plot)
                else {
                    continue;
                };

                let structural_layers = self
                    .indicators
                    .panel_output_layers(indicator_panel.panel_index)
                    .into_iter()
                    .filter(|layer| layer.visible && layer.purpose.is_plot())
                    .collect::<Vec<_>>();
                frame.with_clip(panel_plot, |frame| {
                    for layer in &structural_layers {
                        let output = &layer.presentation_output;
                        let Some(spec) = self.indicators.indicator_output_spec(output) else {
                            continue;
                        };
                        marks.draw_indicator_structural_output(
                            frame,
                            layer,
                            spec.value_type,
                            |value| scene.map_indicator_plot(indicator_panel.panel_index, value),
                        );
                    }
                    for value_id in self
                        .indicators
                        .panel_indicator_value_ids(indicator_panel.panel_index)
                    {
                        if !self
                            .indicators
                            .panel_indicator_visible(indicator_panel.panel_index, value_id)
                        {
                            continue;
                        }
                        marks.draw_indicator_markers_and_levels(frame, value_id, |value| {
                            scene.map_indicator_plot(indicator_panel.panel_index, value)
                        });
                    }
                });

                let output_layers = self
                    .indicators
                    .panel_output_layers(indicator_panel.panel_index)
                    .into_iter()
                    .filter(|layer| {
                        layer.visible
                            && layer.purpose.is_plot()
                            && matches!(layer.mark, MarkKind::Candle | MarkKind::Bar(_))
                            && layer.data_kind != LayerDataKind::Ohlc
                            && self
                                .indicators
                                .indicator_output_spec(&layer.presentation_output)
                                .is_some_and(|spec| {
                                    spec.value_type == data::chart::kline::OutputValueType::Number
                                })
                    })
                    .collect::<Vec<_>>();
                if output_layers.is_empty() {
                    continue;
                }

                frame.with_clip(panel_plot, |frame| {
                    marks.draw_indicator_bars(
                        frame,
                        indicator_panel.panel_index,
                        &output_layers,
                        indicator_width_phys,
                    );
                });
            }

            if let Some(primary_panel_id) = self.coordinates.composition.primary_panel_id()
                && let Some(primary_panel) = self.coordinates.composition.panel(primary_panel_id)
            {
                let base_series_anchor = scene
                    .primary
                    .series_percent_anchors
                    .first()
                    .copied()
                    .flatten();
                let primary_plot = *scene.primary_plot();

                let region_ids = self
                    .indicators
                    .primary_overlay_entries()
                    .into_iter()
                    .filter_map(|(value_id, visible)| visible.then_some(value_id))
                    .collect::<Vec<_>>();
                frame.with_clip(primary_plot, |frame| {
                    for value_id in region_ids {
                        marks.draw_indicator_regions(frame, value_id, |value| {
                            scene.map_primary_plot_with_anchor(value, base_series_anchor)
                        });
                    }
                });

                self.footprints.fill_footprint_poc_overlay(
                    frame,
                    scene,
                    palette,
                    generated_accents,
                    pixels,
                );
                self.study_objects.paint(
                    LayerPaintPhase::BeforeIndicators,
                    context,
                    layers,
                    frame,
                    palette,
                    generated_accents,
                    pixels,
                );

                let structural_layers = primary_panel
                    .layers
                    .iter()
                    .filter_map(|layer| {
                        let output = layer.source.indicator_output()?;
                        let resolved = self
                            .indicators
                            .resolved_indicator_layer_for_composition_layer(layer)?;
                        (layer.visible
                            && resolved.purpose.is_plot()
                            && !self
                                .indicators
                                .indicator_is_unavailable(Some(output.instance_id)))
                        .then_some(resolved)
                    })
                    .collect::<Vec<_>>();
                frame.with_clip(primary_plot, |frame| {
                    let mut annotation_ids = FxHashSet::default();
                    for layer in &structural_layers {
                        let output = &layer.presentation_output;
                        let Some(spec) = self.indicators.indicator_output_spec(output) else {
                            continue;
                        };
                        marks.draw_indicator_structural_output(
                            frame,
                            layer,
                            spec.value_type,
                            |value| scene.map_primary_plot_with_anchor(value, base_series_anchor),
                        );
                        if annotation_ids.insert(output.instance_id) {
                            marks.draw_indicator_markers_and_levels(
                                frame,
                                output.instance_id,
                                |value| {
                                    scene.map_primary_plot_with_anchor(value, base_series_anchor)
                                },
                            );
                        }
                    }
                });

                frame.with_clip(primary_plot, |frame| {
                    for layer in &primary_panel.layers {
                        if !layer.visible {
                            continue;
                        }

                        let Some(resolved_layer) = self
                            .indicators
                            .resolved_indicator_layer_for_composition_layer(layer)
                        else {
                            continue;
                        };
                        if !resolved_layer.purpose.is_plot() {
                            continue;
                        }
                        let value_id = resolved_layer.base_output.instance_id;
                        if self.indicators.indicator_is_unavailable(Some(value_id)) {
                            continue;
                        }

                        let output = &resolved_layer.presentation_output;
                        if self
                            .indicators
                            .indicator_output_spec(output)
                            .is_some_and(|spec| {
                                spec.value_type != data::chart::kline::OutputValueType::Number
                            })
                        {
                            // Boolean channels are event/table values. They do
                            // not have a numeric y-coordinate until a compatible
                            // mark is introduced.
                            continue;
                        }
                        let mark = resolved_layer.mark;
                        for channel in self
                            .indicators
                            .overlay_channels_for_layer(Some(output))
                            .into_iter()
                        {
                            if matches!(mark, MarkKind::Point | MarkKind::Cross) {
                                marks.draw_points(
                                    frame,
                                    value_id,
                                    output,
                                    channel,
                                    mark,
                                    resolved_layer.required_input,
                                    |value| {
                                        scene
                                            .map_primary_plot_with_anchor(value, base_series_anchor)
                                    },
                                );
                                continue;
                            }
                            let source_channel = channel.source;
                            let has_dynamic_style = channel.style_by.is_some()
                                || self
                                    .indicators
                                    .indicator_output_spec_for_channel(value_id, source_channel)
                                    .is_some_and(|spec| spec.style_by.is_some());
                            let static_color = (!has_dynamic_style).then(|| {
                                self.indicators.overlay_channel_color_for_output(
                                    Some(value_id),
                                    Some(output),
                                    &channel,
                                    palette,
                                    generated_accents,
                                )
                            });
                            marks.draw_line(
                                frame,
                                value_id,
                                output,
                                &channel,
                                mark,
                                resolved_layer.required_input,
                                primary_plot,
                                |value| {
                                    scene.map_primary_plot_with_anchor(value, base_series_anchor)
                                },
                                scene.map_primary_plot_with_anchor_f32(0.0, base_series_anchor),
                                |series, index| {
                                    if has_dynamic_style {
                                        self.indicators.overlay_channel_color_for_channel_at(
                                            series,
                                            index,
                                            value_id,
                                            value_id,
                                            source_channel,
                                            &channel,
                                            palette,
                                            generated_accents,
                                        )
                                    } else {
                                        static_color.expect("static overlay color is precomputed")
                                    }
                                },
                            );
                        }
                    }
                });
            }
        }

        if layer == CanvasLayer::PlotUnderlay {
            return;
        }
        if layer == CanvasLayer::StudyUnderlay {
            self.study_objects.paint(
                LayerPaintPhase::Underlay,
                context,
                layers,
                frame,
                palette,
                generated_accents,
                pixels,
            );
            return;
        }

        if layer == CanvasLayer::PriceBars
            && self.footprints.candlestick.visible
            && matches!(primary_plot_detail, PrimaryPlotDetail::CandleOnly)
            && matches!(scene.primary.mark, MarkKind::Candle | MarkKind::Bar(_))
        {
            let primary_plot = *scene.primary_plot();
            frame.with_clip(primary_plot, |frame| {
                let anchor = scene
                    .primary
                    .series_percent_anchors
                    .first()
                    .copied()
                    .flatten();
                marks.draw_candles(
                    frame,
                    |value| scene.map_primary_plot_with_anchor_f32(value, anchor),
                    |bullish| {
                        self.footprints
                            .candlestick_color(bullish, palette, generated_accents)
                    },
                );
            });
        }

        // Confirmed stacked zones stay highlighted in the CandleOnly /
        // ClusterOverview fallback (spacing below the footprint column
        // minimum): no clusters render there, but the zone bands and
        // stats labels do, over the candles drawn above.
        if layer == CanvasLayer::PriceBars
            && self.trade_data_enabled
            && matches!(primary_plot_detail, PrimaryPlotDetail::CandleOnly)
            && self.footprints.footprint.visible
            && self.footprints.footprint.imbalance.show
        {
            self.footprints
                .fill_confirmed_footprint_zones(frame, scene, palette, pixels);
        }

        if layer == CanvasLayer::PriceBars
            && matches!(primary_plot_detail, PrimaryPlotDetail::Footprint)
        {
            self.footprints.fill_footprint_overlay(
                frame,
                scene,
                palette,
                generated_accents,
                self.footprints.footprint.visible,
                pixels,
            );
        }

        if layer == CanvasLayer::PriceBars
            && self.trade_data_enabled
            && self.footprints.footprint.visible
            && self.footprints.footprint.signals.show
        {
            self.footprints
                .fill_order_flow_signals(frame, scene, palette, pixels);
        }

        if layer == CanvasLayer::PriceBars {
            self.study_objects.paint(
                LayerPaintPhase::AfterIndicators,
                context,
                layers,
                frame,
                palette,
                generated_accents,
                pixels,
            );
            return;
        }

        let primary_plot = *scene.primary_plot();
        frame.with_clip(primary_plot, |frame| {
            for series_index in 0..self.coordinates.series.len() {
                if !self.coordinates.series_participates_in_primary_plot(
                    self.coordinates.series[series_index].ticker_info,
                ) {
                    continue;
                }
                marks.draw_series_line(frame, series_index);
            }
        });

        for indicator_panel in &scene.indicator_panels {
            if self
                .indicators
                .panel_indicator_value_ids(indicator_panel.panel_index)
                .iter()
                .all(|value_id| self.indicators.indicator_is_unavailable(Some(*value_id)))
            {
                continue;
            }

            let Some(panel_plot) = scene
                .layout
                .panel(indicator_panel.panel_index)
                .map(|panel| panel.plot)
            else {
                continue;
            };

            let output_layers = self
                .indicators
                .panel_output_layers(indicator_panel.panel_index)
                .into_iter()
                .filter(|layer| {
                    layer.visible
                        && layer.purpose.is_plot()
                        && layer.mark.is_series_line_like()
                        && self
                            .indicators
                            .indicator_output_spec(&layer.presentation_output)
                            .is_some_and(|spec| {
                                spec.value_type == data::chart::kline::OutputValueType::Number
                            })
                })
                .collect::<Vec<_>>();
            if output_layers.is_empty() {
                continue;
            }

            frame.with_clip(panel_plot, |frame| {
                for layer in &output_layers {
                    let output = &layer.presentation_output;
                    let Some(channel) = self.indicators.overlay_channels_for_layer(Some(output))
                    else {
                        continue;
                    };
                    marks.draw_line(
                        frame,
                        output.instance_id,
                        output,
                        &channel,
                        layer.mark,
                        layer.required_input,
                        panel_plot,
                        |value| scene.map_indicator_plot(indicator_panel.panel_index, value),
                        scene
                            .map_indicator_plot(indicator_panel.panel_index, 0.0)
                            .unwrap_or(panel_plot.y + panel_plot.height),
                        |series, index| {
                            self.indicators.overlay_channel_color_for_output_at(
                                series,
                                index,
                                Some(output.instance_id),
                                Some(output),
                                &channel,
                                palette,
                                generated_accents,
                            )
                        },
                    );
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widget::chart::kline::{
        composition::{ChartComposition, PanelScaleMode},
        layout::{PanelLayoutTree, build_panel_stack},
        presentation::IndicatorPresentationContext,
        scene::{PanelDomainState, PrimaryScale, SceneInteraction, XViewport},
    };
    use crate::window::PixelRatio;
    use data::UserTimezone;
    use data::chart::Basis;
    use data::chart::kline::series::KlineSeries;
    use data::chart::kline::viewport::{HorizontalWorld, PanelValueScale, XAxis, YUnitRange};
    use data::chart::kline::{
        CandlestickConfig, FootprintConfig, FootprintImbalanceConfig, IndicatorHost,
        IndicatorInstanceStore, SeriesColor,
    };
    use exchange::adapter::Exchange;
    use exchange::unit::{MinTicksize, Price, PriceStep, Qty};
    use exchange::{Kline, Ticker, TickerInfo, Timeframe, Trade, UnixMs, Volume};
    use iced::advanced::Layout;
    use iced::advanced::layout::Node;
    use iced::{Point, Size};

    fn test_layout_tree(plot_width: f32, plot_height: f32) -> PanelLayoutTree {
        let y_axis_width = 60.0;
        let x_axis_height = 24.0;
        let stack = build_panel_stack(1, &[], Size::new(plot_width, plot_height), 0.0);
        let y_axis =
            Node::new(Size::new(y_axis_width, plot_height)).move_to(Point::new(plot_width, 0.0));
        let row = Node::with_children(
            Size::new(plot_width + y_axis_width, plot_height),
            vec![stack, y_axis],
        );
        let x_axis = Node::new(Size::new(plot_width + y_axis_width, x_axis_height))
            .move_to(Point::new(0.0, plot_height));
        let root_node = Node::with_children(
            Size::new(plot_width + y_axis_width, plot_height + x_axis_height),
            vec![row, x_axis],
        );
        PanelLayoutTree::from_layout(
            Layout::new(&root_node),
            &ChartComposition::prototype_kline().panels,
        )
        .expect("test panel layout tree")
    }

    fn test_zone_series() -> KlineSeries {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let base_step = PriceStep::from(MinTicksize::new(0));
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, base_step);
        let t0 = UnixMs::new(60_000);
        let klines = vec![
            Kline::new(
                t0,
                100.0,
                103.0,
                99.0,
                102.0,
                Volume::TotalOnly(Qty::from_f64(125.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(120_000),
                101.5,
                102.0,
                101.0,
                101.5,
                Volume::TotalOnly(Qty::ZERO),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(180_000),
                102.5,
                103.0,
                102.0,
                102.5,
                Volume::TotalOnly(Qty::ZERO),
                ticker_info.min_ticksize,
            ),
        ];
        series.insert_klines(&klines, basis);
        let trades = vec![
            Trade::native(
                UnixMs::new(60_001),
                true,
                Price::from_f64(99.0),
                Qty::from_f64(5.0),
            ),
            Trade::native(
                UnixMs::new(60_002),
                false,
                Price::from_f64(100.0),
                Qty::from_f64(35.0),
            ),
            Trade::native(
                UnixMs::new(60_003),
                true,
                Price::from_f64(100.0),
                Qty::from_f64(5.0),
            ),
            Trade::native(
                UnixMs::new(60_004),
                false,
                Price::from_f64(101.0),
                Qty::from_f64(35.0),
            ),
            Trade::native(
                UnixMs::new(60_005),
                true,
                Price::from_f64(101.0),
                Qty::from_f64(5.0),
            ),
            Trade::native(
                UnixMs::new(60_006),
                false,
                Price::from_f64(102.0),
                Qty::from_f64(35.0),
            ),
            Trade::native(
                UnixMs::new(60_007),
                true,
                Price::from_f64(102.0),
                Qty::from_f64(5.0),
            ),
        ];
        series.insert_time_trades(&trades);
        series
    }

    fn test_scene_for_series(series: &[KlineSeries], plot_width: f32, spacing_px: f32) -> Scene {
        let basis = Basis::Time(Timeframe::M1);
        let x_axis = XAxis::for_series(basis, series).expect("x axis");
        let bounds = x_axis.data_bounds(series).expect("data bounds");
        let hw = HorizontalWorld::new(spacing_px, 0.0);
        let (min_unit, max_unit, right_x_unit) = hw.visible_window(bounds, plot_width);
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
            layout: test_layout_tree(plot_width, 200.0),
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
    fn viewport_pan_and_zoom_preserve_visible_ohlcv() {
        // Synthetic one-minute candles, in base-asset volume units.
        let fixture = [
            (60_000, 100.0, 103.0, 99.0, 102.0, 125.0),
            (120_000, 102.0, 105.0, 101.0, 104.0, 130.0),
            (180_000, 104.0, 107.0, 103.0, 106.0, 135.0),
            (240_000, 106.0, 109.0, 105.0, 108.0, 140.0),
        ];
        let ticker = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let mut series = KlineSeries::new_with_basis(
            ticker,
            SeriesColor::default(),
            basis,
            PriceStep::from(MinTicksize::new(0)),
        );
        let candles: Vec<_> = fixture
            .iter()
            .map(|&(time, open, high, low, close, volume)| {
                Kline::new(
                    UnixMs::new(time),
                    open,
                    high,
                    low,
                    close,
                    Volume::TotalOnly(Qty::from_f64(volume)),
                    ticker.min_ticksize,
                )
            })
            .collect();
        series.insert_klines(&candles, basis);
        let series = vec![series];
        let axis = XAxis::for_series(basis, &series).unwrap();
        let bounds = axis.data_bounds(&series).unwrap();
        let width = 48.0;
        let initial = HorizontalWorld::new(12.0, 0.0);
        let (_, _, right) = initial.visible_window(bounds, width);
        let zoomed = initial.zoom_around_screen(right, 0.0, 0.0, 1000.0);
        let panned = zoomed.with_offset(zoomed.offset() - 2.0);
        let visible = |world: HorizontalWorld| {
            let (min, max, _) = world.visible_window(bounds, width);
            let window = series[0].bar_unit_window(axis, min, max);
            window
                .values()
                .iter()
                .enumerate()
                .map(|(local, _)| {
                    let index = window.global_index(local).unwrap();
                    let bar = series[0].point_at(index).unwrap().kline;
                    assert_eq!(*bar, candles[index]);
                    bar.time.as_u64()
                })
                .collect::<Vec<_>>()
        };
        let initial_ids = visible(initial);
        let zoomed_ids = visible(zoomed);
        let panned_ids = visible(panned);
        assert_eq!(initial_ids, vec![60_000, 120_000, 180_000, 240_000]);
        assert!(zoomed_ids.len() < initial_ids.len());
        assert_ne!(panned_ids, zoomed_ids);
        assert!(panned_ids.iter().all(|id| initial_ids.contains(id)));
    }

    #[test]
    fn footprint_zone_renders_in_candle_only_path() {
        let series = vec![test_zone_series()];
        let composition = ChartComposition::prototype_kline();
        let host = IndicatorHost::default();
        let instances = IndicatorInstanceStore::default();
        let presentation =
            IndicatorPresentationContext::new(Default::default(), std::sync::Arc::from([]));
        let study_objects = StudyObjects::default();
        let layers = StudyStates::default();
        let candlestick = CandlestickConfig::default();
        let palette = *iced::Theme::Dark.extended_palette();
        let accents = [iced::Color::TRANSPARENT; ACCENT_COUNT];
        let pixels = PixelGeometry::new(PixelRatio::default(), Point::ORIGIN);

        for spacing_px in [10.0_f32, 4.0_f32] {
            assert_eq!(
                primary_plot_detail(true, spacing_px),
                PrimaryPlotDetail::CandleOnly
            );
            let scene = test_scene_for_series(&series, 400.0, spacing_px);

            let mut footprint_on = FootprintConfig::default().with_visible(true);
            footprint_on.imbalance = FootprintImbalanceConfig::default().with_show(true);
            let renderer_with_zones = PlotRenderer {
                coordinates: ChartCoordinates {
                    series: &series,
                    composition: &composition,
                    basis: Basis::Time(Timeframe::M1),
                    timezone: UserTimezone::Utc,
                },
                indicators: IndicatorView {
                    series: &series,
                    composition: &composition,
                    host: &host,
                    instances: &instances,
                    presentation: &presentation,
                },
                footprints: FootprintRenderer {
                    series: &series,
                    candlestick: &candlestick,
                    footprint: &footprint_on,
                },
                study_objects: &study_objects,
                trade_data_enabled: true,
            };

            let mut footprint_off = footprint_on;
            footprint_off.imbalance = FootprintImbalanceConfig::default().with_show(false);
            let renderer_without_zones = PlotRenderer {
                footprints: FootprintRenderer {
                    series: &series,
                    candlestick: &candlestick,
                    footprint: &footprint_off,
                },
                ..renderer_with_zones
            };

            let mut with_zones = PaintInputs::default();
            renderer_with_zones.paint(
                &mut with_zones,
                &scene,
                &layers,
                &palette,
                &accents,
                pixels,
                CanvasLayer::PriceBars,
            );

            let mut without_zones = PaintInputs::default();
            renderer_without_zones.paint(
                &mut without_zones,
                &scene,
                &layers,
                &palette,
                &accents,
                pixels,
                CanvasLayer::PriceBars,
            );

            assert_ne!(
                with_zones, without_zones,
                "confirmed stacked zones must render in CandleOnly/ClusterOverview fallback at spacing {spacing_px}px"
            );
            let debug_with = format!("{with_zones:?}");
            let debug_without = format!("{without_zones:?}");
            assert!(
                debug_with.contains("Vol "),
                "CandleOnly path at {spacing_px}px must render confirmed zone stats label: {debug_with}"
            );
            assert!(
                !debug_without.contains("Vol "),
                "control without imbalance enabled must not render zone stats label"
            );
        }
    }

    #[test]
    fn footprint_zone_not_rendered_in_candle_only_path_when_trade_data_disabled() {
        let series = vec![test_zone_series()];
        let composition = ChartComposition::prototype_kline();
        let host = IndicatorHost::default();
        let instances = IndicatorInstanceStore::default();
        let presentation =
            IndicatorPresentationContext::new(Default::default(), std::sync::Arc::from([]));
        let study_objects = StudyObjects::default();
        let layers = StudyStates::default();
        let candlestick = CandlestickConfig::default();
        let palette = *iced::Theme::Dark.extended_palette();
        let accents = [iced::Color::TRANSPARENT; ACCENT_COUNT];
        let pixels = PixelGeometry::new(PixelRatio::default(), Point::ORIGIN);
        let spacing_px = 4.0_f32;

        // Disabled trade data also resolves to CandleOnly, so the detail
        // alone must not be sufficient to paint confirmed zones.
        assert_eq!(
            primary_plot_detail(false, spacing_px),
            PrimaryPlotDetail::CandleOnly
        );
        let scene = test_scene_for_series(&series, 400.0, spacing_px);

        let mut footprint_on = FootprintConfig::default().with_visible(true);
        footprint_on.imbalance = FootprintImbalanceConfig::default().with_show(true);
        let renderer_disabled_with_zones = PlotRenderer {
            coordinates: ChartCoordinates {
                series: &series,
                composition: &composition,
                basis: Basis::Time(Timeframe::M1),
                timezone: UserTimezone::Utc,
            },
            indicators: IndicatorView {
                series: &series,
                composition: &composition,
                host: &host,
                instances: &instances,
                presentation: &presentation,
            },
            footprints: FootprintRenderer {
                series: &series,
                candlestick: &candlestick,
                footprint: &footprint_on,
            },
            study_objects: &study_objects,
            trade_data_enabled: false,
        };

        let mut footprint_off = footprint_on;
        footprint_off.imbalance = FootprintImbalanceConfig::default().with_show(false);
        let renderer_disabled_without_zones = PlotRenderer {
            footprints: FootprintRenderer {
                series: &series,
                candlestick: &candlestick,
                footprint: &footprint_off,
            },
            ..renderer_disabled_with_zones
        };

        let renderer_enabled_with_zones = PlotRenderer {
            coordinates: ChartCoordinates {
                series: &series,
                composition: &composition,
                basis: Basis::Time(Timeframe::M1),
                timezone: UserTimezone::Utc,
            },
            indicators: IndicatorView {
                series: &series,
                composition: &composition,
                host: &host,
                instances: &instances,
                presentation: &presentation,
            },
            footprints: FootprintRenderer {
                series: &series,
                candlestick: &candlestick,
                footprint: &footprint_on,
            },
            study_objects: &study_objects,
            trade_data_enabled: true,
        };
        let mut enabled = PaintInputs::default();
        renderer_enabled_with_zones.paint(
            &mut enabled,
            &scene,
            &layers,
            &palette,
            &accents,
            pixels,
            CanvasLayer::PriceBars,
        );
        assert!(
            format!("{enabled:?}").contains("Vol "),
            "positive control with trade data enabled must render the zone stats label"
        );

        let mut disabled = PaintInputs::default();
        renderer_disabled_with_zones.paint(
            &mut disabled,
            &scene,
            &layers,
            &palette,
            &accents,
            pixels,
            CanvasLayer::PriceBars,
        );
        let mut control = PaintInputs::default();
        renderer_disabled_without_zones.paint(
            &mut control,
            &scene,
            &layers,
            &palette,
            &accents,
            pixels,
            CanvasLayer::PriceBars,
        );

        assert!(
            !format!("{disabled:?}").contains("Vol "),
            "confirmed zones must never paint when trade data is disabled"
        );
        assert_eq!(
            disabled, control,
            "disabled-trade-data paint must match the no-zones control"
        );
    }
}
