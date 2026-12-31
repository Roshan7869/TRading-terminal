use super::super::interaction::LayerContext;
use super::super::painting::PaintInputs;
use super::LayerPaintPhase;
use super::developing::{current_period_developing, paint_developing_lines};
use super::nodes::paint_volume_nodes;
use crate::widget::chart::kline::footprint::{self, PixelRows};
use crate::widget::chart::kline::painting::PixelGeometry;
use crate::widget::chart::kline::scene::Scene;
use crate::widget::resolve_theme_color;
use data::chart::Basis;
use data::chart::kline::footprint::ClusterKind;
use data::chart::kline::poc::{NPoc, PocFillAt};
use data::chart::kline::studies::analysis::AnalysisCache;
use data::chart::kline::{
    DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT, KlineStudy, ProfileDistribution, ProfilePeriod,
    RecurringKlineProfileIndex, StudyDataSource, VolumeProfileColorConfig, VolumeProfileColorSlot,
    VolumeProfileSchedule,
};
use data::config::theme::ACCENT_COUNT;
use exchange::unit::{Price, PriceStep, Qty};
use exchange::{Kline, TickerInfo, UnixMs};
use iced::theme::palette::Extended;
use iced::widget::canvas::{self, LineDash};
use iced::{Point, Size};
use std::collections::BTreeMap;
use std::{cell::RefCell, sync::Arc};

/// Shortest row a profile is drawn with.
const PROFILE_ROW_MIN_PX: f32 = 6.0;

/// What sets a session profile apart from the visible-range one.
#[derive(Clone, Copy, Default)]
struct SessionProfileLook {
    /// Y of the value area high and low; bars outside it are dimmed.
    value_area_y: Option<(f32, f32)>,
    /// The newest session, whose POC no later session can have filled.
    latest: bool,
}

/// A horizontal 1 px dotted line at `y` from `from_x` to `to_x`.
fn draw_dotted_level(
    frame: &mut PaintInputs,
    y: f32,
    from_x: f32,
    to_x: f32,
    color: iced::Color,
    pixels: PixelGeometry,
) {
    if !y.is_finite() || !from_x.is_finite() || !to_x.is_finite() || to_x <= from_x {
        return;
    }
    let stroke = canvas::Stroke {
        width: pixels.quantized_stroke_width(1.0).0,
        line_dash: LineDash {
            segments: &[1.0, 2.0],
            offset: 0,
        },
        ..Default::default()
    }
    .with_color(color);
    frame.stroke(
        &canvas::Path::line(Point::new(from_x, y), Point::new(to_x, y)),
        stroke,
    );
}

pub enum ProfileBarSource<'a> {
    Empty,
    External {
        bars: &'a BTreeMap<UnixMs, Kline>,
        revision: u64,
    },
    Chart {
        retained: (UnixMs, UnixMs),
        revision: u64,
    },
}

impl ProfileBarSource<'_> {
    fn collect_visible(
        &self,
        series: &data::chart::kline::series::KlineSeries,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Vec<Kline> {
        if earliest >= latest {
            return Vec::new();
        }
        match self {
            Self::Empty => Vec::new(),
            Self::External { bars, .. } => {
                bars.range(earliest..latest).map(|(_, bar)| *bar).collect()
            }
            Self::Chart { retained, .. } => {
                let start = earliest.max(retained.0);
                let end = latest.min(retained.1);
                series.klines_in_range(start, end)
            }
        }
    }

    fn key(&self) -> ProfileSourceKey {
        match self {
            Self::Empty => ProfileSourceKey::Empty,
            Self::External { revision, .. } => ProfileSourceKey::External(*revision),
            Self::Chart { retained, revision } => ProfileSourceKey::Chart {
                retained: *retained,
                revision: *revision,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileSourceKey {
    Empty,
    External(u64),
    Chart {
        retained: (UnixMs, UnixMs),
        revision: u64,
    },
}

#[derive(PartialEq)]
struct VisibleProfileKey {
    source: ProfileSourceKey,
    ticker: TickerInfo,
    basis: Basis,
    earliest: UnixMs,
    latest: UnixMs,
    tick_size: PriceStep,
}

struct VisibleProfile {
    key: VisibleProfileKey,
    distribution: Option<Arc<ProfileDistribution>>,
}

#[derive(Default)]
pub struct VolumeProfileState {
    visible: RefCell<Option<VisibleProfile>>,
}

impl VolumeProfileState {
    fn resolve(
        &self,
        key: VisibleProfileKey,
        calculate: impl FnOnce() -> Option<ProfileDistribution>,
    ) -> Option<Arc<ProfileDistribution>> {
        let mut cached = self.visible.borrow_mut();
        if cached.as_ref().is_none_or(|profile| profile.key != key) {
            *cached = Some(VisibleProfile {
                key,
                distribution: calculate().map(Arc::new),
            });
        }
        cached.as_ref()?.distribution.clone()
    }
}

pub struct VolumeProfileObject<'a> {
    studies: Vec<KlineStudy>,
    profile_bars: ProfileBarSource<'a>,
    recurring_profiles: &'a BTreeMap<ProfilePeriod, RecurringKlineProfileIndex>,
    analysis: &'a AnalysisCache,
}

impl<'a> VolumeProfileObject<'a> {
    pub fn new(
        studies: Vec<KlineStudy>,
        profile_bars: ProfileBarSource<'a>,
        recurring_profiles: &'a BTreeMap<ProfilePeriod, RecurringKlineProfileIndex>,
        analysis: &'a AnalysisCache,
    ) -> Self {
        Self {
            studies,
            profile_bars,
            recurring_profiles,
            analysis,
        }
    }

    pub(super) fn paint(
        &self,
        phase: LayerPaintPhase,
        context: LayerContext<'_>,
        state: &VolumeProfileState,
        frame: &mut PaintInputs,
        palette: &Extended,
        accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        if phase == LayerPaintPhase::BeforeIndicators {
            self.fill_volume_profile_overlay(frame, context, state, palette, accents, pixels);
        }
    }

    fn draw_profile_distribution(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        distribution: &ProfileDistribution,
        colors: VolumeProfileColorConfig,
        profile_edge: f32,
        profile_width: f32,
        bar_alpha: f32,
        opacity_scale: f32,
        line_start: f32,
        naked_line_end: f32,
        grow_right: bool,
        session: SessionProfileLook,
        pixels: PixelGeometry,
    ) {
        let tick_size = distribution.price_step;
        let max_qty = distribution.max_qty.to_f64();
        if max_qty <= 0.0 || !max_qty.is_finite() {
            return;
        }

        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let min_row_height = pixels.logical_width_from_physical(1);
        let sell_color = resolve_theme_color(
            colors.color_for(VolumeProfileColorSlot::Sell),
            palette,
            generated_accents,
        )
        .scale_alpha(bar_alpha);
        let buy_color = resolve_theme_color(
            colors.color_for(VolumeProfileColorSlot::Buy),
            palette,
            generated_accents,
        )
        .scale_alpha(bar_alpha);
        let unknown_color = palette.background.strong.text.scale_alpha(bar_alpha);
        let poc_fill = resolve_theme_color(
            colors.color_for(VolumeProfileColorSlot::NakedPoc),
            palette,
            generated_accents,
        );
        let poc_y = distribution
            .poc
            .map(|poc| scene.map_primary_plot_with_anchor_f32(poc.price.to_f32_lossy(), anchor));

        let plot = *scene.primary_plot();
        let body_left = if grow_right {
            profile_edge
        } else {
            profile_edge - profile_width
        };
        if profile_width > 0.0
            && body_left < plot.x + plot.width
            && body_left + profile_width > plot.x
        {
            let profile_width = profile_width.max(min_row_height);
            // Join rows until they are tall enough to read as a shape.
            let row_step =
                footprint::display_row_step(scene, tick_size, anchor, PROFILE_ROW_MIN_PX);
            let mut joined: BTreeMap<Price, (Qty, Qty, Qty)> = BTreeMap::new();
            if row_step != tick_size {
                for level in &distribution.levels {
                    let row = joined
                        .entry(level.price.round_to_step(row_step))
                        .or_default();
                    row.0 += level.positive_qty;
                    row.1 += level.negative_qty;
                    row.2 += level.unknown_qty;
                }
            }
            let rows = (joined.is_empty()
                && footprint::coalesce_price_rows(scene, tick_size, anchor, pixels))
            .then(|| {
                let mut rows = PixelRows::new(*scene.primary_plot(), pixels);
                for level in &distribution.levels {
                    rows.add(
                        scene.map_primary_plot_with_anchor_f32(level.price.to_f32_lossy(), anchor),
                        level.positive_qty,
                        level.negative_qty,
                        level.unknown_qty,
                    );
                }
                rows
            });
            let max_qty = joined
                .values()
                .map(|row| (row.0 + row.1 + row.2).to_f64())
                .reduce(f64::max)
                .filter(|max| *max > 0.0)
                .unwrap_or(max_qty);
            let max_qty = rows.as_ref().map_or(max_qty, |rows| {
                let coalesced_max = rows.max_qty(ClusterKind::VolumeProfile).to_f64();
                if coalesced_max > 0.0 {
                    coalesced_max
                } else {
                    max_qty
                }
            });
            let mut draw_row =
                |y: f32, row_height: f32, positive: Qty, negative: Qty, unknown: Qty| {
                    let row_height = row_height.max(min_row_height);
                    let row_top = y - row_height * 0.5;
                    let row_bottom = row_top + row_height;
                    let is_poc_row =
                        poc_y.is_some_and(|poc_y| (y - poc_y).abs() < row_height * 0.5);
                    let outside_value_area = session
                        .value_area_y
                        .is_some_and(|(high, low)| y < high.min(low) || y > high.max(low));
                    let dim = |color: iced::Color| {
                        color.scale_alpha(if outside_value_area { 0.5 } else { 1.0 })
                    };
                    if row_bottom < scene.primary_plot().y
                        || row_top > scene.primary_plot().y + scene.primary_plot().height
                    {
                        return;
                    }
                    let total_qty = (positive + negative + unknown).to_f64();
                    if total_qty <= 0.0 {
                        return;
                    }

                    let total_width = profile_width * (total_qty / max_qty).clamp(0.0, 1.0) as f32;
                    if total_width <= 0.0 {
                        return;
                    }

                    let row_span = pixels.snapped_y_span(
                        row_top,
                        row_top + (row_height - min_row_height).max(min_row_height),
                    );

                    let left = if grow_right {
                        profile_edge
                    } else {
                        profile_edge - total_width
                    };
                    let left_span = pixels.snapped_x_span(left, left + total_width);
                    let ratio = pixels.ratio();
                    let width_px = (left_span.size * ratio).round() as i64;
                    if width_px <= 0 {
                        return;
                    }
                    if is_poc_row {
                        frame.fill_rectangle(
                            Point::new(left_span.start, row_span.start),
                            Size::new(left_span.size, row_span.size),
                            poc_fill,
                        );
                        return;
                    }
                    let [sell_px, buy_px, unknown_px] = footprint::split_pixels(
                        width_px,
                        [negative.units, positive.units, unknown.units],
                    );

                    let mut x = left_span.start;
                    for (px, color) in [
                        (sell_px, dim(sell_color)),
                        (buy_px, dim(buy_color)),
                        (unknown_px, dim(unknown_color)),
                    ] {
                        if px <= 0 {
                            continue;
                        }
                        let width = px as f32 / ratio;
                        frame.fill_rectangle(
                            Point::new(x, row_span.start),
                            Size::new(width, row_span.size),
                            color,
                        );
                        x += width;
                    }
                };
            if !joined.is_empty() {
                for (price, (positive, negative, unknown)) in joined {
                    draw_row(
                        scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor),
                        footprint::row_height(scene, price, row_step, anchor),
                        positive,
                        negative,
                        unknown,
                    );
                }
            } else if let Some(rows) = rows {
                for (y, positive, negative, unknown) in rows.rows() {
                    draw_row(y, rows.bucket_height, positive, negative, unknown);
                }
            } else {
                for level in &distribution.levels {
                    let y =
                        scene.map_primary_plot_with_anchor_f32(level.price.to_f32_lossy(), anchor);
                    draw_row(
                        y,
                        footprint::row_height(scene, level.price, tick_size, anchor),
                        level.positive_qty,
                        level.negative_qty,
                        level.unknown_qty,
                    );
                }
            }
        }

        paint_volume_nodes(
            frame,
            scene,
            pixels,
            distribution,
            colors,
            palette,
            generated_accents,
            body_left,
            profile_width,
        );

        let Some(poc) = distribution.poc else {
            return;
        };
        // The newest session has no later profile to fill its POC yet, so its POC
        // still runs on as a naked line.
        let naked = match poc.status {
            NPoc::Naked => true,
            NPoc::None => session.latest,
            NPoc::Filled { .. } => false,
        };
        let (line_end, line_color) = match poc.status {
            NPoc::Filled {
                at: PocFillAt::Time(at),
            } if colors.show_poc => (
                scene
                    .x
                    .axis
                    .unit_from_time_f32(at)
                    .map(|unit| scene.map_x_plot_f32(unit))
                    .unwrap_or(naked_line_end),
                resolve_theme_color(
                    colors.color_for(VolumeProfileColorSlot::FilledPoc),
                    palette,
                    generated_accents,
                )
                .scale_alpha((0.85 * opacity_scale).min(1.0)),
            ),
            _ if naked && (colors.show_poc || colors.show_npoc) => (
                naked_line_end,
                resolve_theme_color(
                    colors.color_for(VolumeProfileColorSlot::NakedPoc),
                    palette,
                    generated_accents,
                )
                .scale_alpha((0.7 * opacity_scale).min(1.0)),
            ),
            _ => return,
        };
        if !line_start.is_finite() || !line_end.is_finite() {
            return;
        }

        let Some(poc_y) = poc_y.filter(|y| y.is_finite()) else {
            return;
        };
        let Some(line) = pixels.positive_x_span(line_start, line_end) else {
            return;
        };
        let raw_line_height = footprint::row_height(scene, poc.price, tick_size, anchor)
            .abs()
            .max(min_row_height)
            .min(1.0_f32.max(min_row_height));
        let line_span =
            pixels.snapped_y_span(poc_y - raw_line_height * 0.5, poc_y + raw_line_height * 0.5);

        frame.fill_rectangle(
            Point::new(line.start, line_span.start),
            Size::new(line.size, line_span.size),
            line_color,
        );
    }

    fn fill_volume_profile_overlay(
        &self,
        frame: &mut PaintInputs,
        context: LayerContext<'_>,
        state: &VolumeProfileState,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        let scene = context.scene;
        let Some(base_series) = context.coordinates.series.first() else {
            return;
        };

        let Some(earliest) = scene.x.axis.time_from_unit(scene.x.min_unit) else {
            return;
        };
        let Some(latest) = scene.x.axis.time_from_unit(scene.x.max_unit) else {
            return;
        };

        let tick_size = base_series.tick_size();
        let visible_profile = self.studies.iter().find_map(|study| {
            if !study.visible() {
                return None;
            }

            if study.volume_profile_schedule()? != VolumeProfileSchedule::VisibleRange {
                return None;
            }

            let colors = study.volume_profile_colors()?;
            let width_ratio = study.volume_profile_width_ratio()?;
            let opacity_ratio = study.volume_profile_opacity_ratio()?;
            let opacity_scale = study.volume_profile_opacity_scale()?;
            let profile = match study.source() {
                StudyDataSource::Kline => state.resolve(
                    VisibleProfileKey {
                        source: self.profile_bars.key(),
                        ticker: base_series.ticker_info,
                        basis: context.coordinates.basis,
                        earliest,
                        latest,
                        tick_size,
                    },
                    || {
                        let bars = self
                            .profile_bars
                            .collect_visible(base_series, earliest, latest);
                        data::chart::kline::kline_volume_profile(&bars, earliest, latest, tick_size)
                    },
                ),
                StudyDataSource::Trades => {
                    base_series.trade_price_distribution(earliest, latest, tick_size)
                }
                StudyDataSource::OrderBook => None,
            };
            profile.map(|profile| (profile, colors, width_ratio, opacity_ratio, opacity_scale))
        });
        let recurring_intervals = self
            .studies
            .iter()
            .filter(|study| study.visible())
            .filter_map(|study| {
                let period = study.recurring_profile_period()?;
                if !study.is_interval_available(context.coordinates.basis) {
                    return None;
                }
                Some((
                    study.source(),
                    period,
                    study.volume_profile_colors()?,
                    study.volume_profile_width_ratio()?,
                    study.volume_profile_opacity_ratio()?,
                    study.volume_profile_opacity_scale()?,
                    tick_size,
                ))
            });
        let profiles = recurring_intervals
            .flat_map(
                |(source, period, colors, width_ratio, opacity_ratio, opacity_scale, tick_size)| {
                    let profiles = match source {
                        StudyDataSource::Kline => self
                            .recurring_profiles
                            .get(&period)
                            .map(|index| {
                                let mut profiles = index.visible_profiles(earliest, latest);
                                // The newest session stays drawn even when it lies left of the view.
                                if let Some(latest_profile) = index.latest_profile()
                                    && !profiles
                                        .iter()
                                        .any(|profile| profile.start == latest_profile.start)
                                {
                                    profiles.push(latest_profile);
                                }
                                profiles
                            })
                            .unwrap_or_default(),
                        StudyDataSource::Trades => base_series.recurring_trade_price_distributions(
                            period, tick_size, earliest, latest,
                        ),
                        StudyDataSource::OrderBook => Vec::new(),
                    };
                    let newest_start = profiles.iter().map(|profile| profile.start).max();
                    profiles.into_iter().map(move |profile| {
                        let is_latest = Some(profile.start) == newest_start;
                        (
                            profile,
                            colors,
                            width_ratio,
                            opacity_ratio,
                            opacity_scale,
                            is_latest,
                        )
                    })
                },
            )
            .collect::<Vec<_>>();
        let developing = self
            .studies
            .iter()
            .filter(|study| study.visible())
            .find_map(|study| {
                let period = study.recurring_profile_period()?;
                let colors = study.volume_profile_colors()?;
                if !colors.show_developing
                    || !study.is_interval_available(context.coordinates.basis)
                {
                    return None;
                }
                let use_trades = study.source() == StudyDataSource::Trades;
                current_period_developing(self.analysis, base_series, period, tick_size, use_trades)
                    .map(|points| (points, colors))
            });
        if visible_profile.is_none() && profiles.is_empty() && developing.is_none() {
            return;
        }

        let primary_plot = *scene.primary_plot();
        let min_profile_width = pixels.logical_width_from_physical(1);
        frame.with_clip(primary_plot, |frame| {
            if let Some((profile, colors, width_ratio, opacity_ratio, opacity_scale)) =
                visible_profile.as_ref()
            {
                self.draw_profile_distribution(
                    frame,
                    scene,
                    palette,
                    generated_accents,
                    profile,
                    *colors,
                    primary_plot.x + primary_plot.width,
                    primary_plot.width * width_ratio,
                    *opacity_ratio,
                    *opacity_scale,
                    primary_plot.x,
                    primary_plot.x + primary_plot.width,
                    false,
                    SessionProfileLook::default(),
                    pixels,
                );
            }

            let anchor = scene
                .primary
                .series_percent_anchors
                .first()
                .copied()
                .flatten();
            for (anchored_profile, colors, width_ratio, opacity_ratio, opacity_scale, is_latest) in
                profiles
            {
                let Some(start_unit) = scene.x.axis.unit_from_time_f32(anchored_profile.start)
                else {
                    continue;
                };
                let Some(end_unit) = scene.x.axis.unit_from_time_f32(anchored_profile.end) else {
                    continue;
                };

                let segment_left = scene.map_x_plot_f32(start_unit);
                let segment_right = scene.map_x_plot_f32(end_unit);
                if !width_ratio.is_finite() || width_ratio <= 0.0 {
                    continue;
                }
                let segment_width = (segment_right - segment_left).abs();
                if !segment_width.is_finite() || segment_width <= 0.0 {
                    continue;
                }
                let profile_width = (segment_width * width_ratio).max(min_profile_width);
                let value_area_y = anchored_profile
                    .distribution
                    .value_area(DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT)
                    .map(|area| {
                        (
                            scene.map_primary_plot_with_anchor_f32(area.vah.to_f32_lossy(), anchor),
                            scene.map_primary_plot_with_anchor_f32(area.val.to_f32_lossy(), anchor),
                        )
                    });

                self.draw_profile_distribution(
                    frame,
                    scene,
                    palette,
                    generated_accents,
                    &anchored_profile.distribution,
                    colors,
                    segment_left,
                    profile_width,
                    opacity_ratio,
                    opacity_scale,
                    segment_left,
                    primary_plot.x + primary_plot.width,
                    true,
                    SessionProfileLook {
                        value_area_y,
                        latest: is_latest,
                    },
                    pixels,
                );

                if let Some((vah_y, val_y)) = value_area_y.filter(|_| is_latest) {
                    let line_color = resolve_theme_color(
                        colors.color_for(VolumeProfileColorSlot::FilledPoc),
                        palette,
                        generated_accents,
                    )
                    .scale_alpha(0.8);
                    for y in [vah_y, val_y] {
                        draw_dotted_level(
                            frame,
                            y,
                            segment_left,
                            primary_plot.x + primary_plot.width,
                            line_color,
                            pixels,
                        );
                    }
                }
            }

            if let Some((points, colors)) = developing.as_ref() {
                paint_developing_lines(
                    frame,
                    scene,
                    pixels,
                    points,
                    *colors,
                    palette,
                    generated_accents,
                );
            }
        });
    }
}
