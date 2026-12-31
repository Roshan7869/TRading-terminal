use crate::{
    theme::ThemeAccents,
    widget::{
        classic_slider_row,
        inspector::{self, InspectorSection},
    },
};
use data::chart::kline::studies::ProfileDisplay;
use data::chart::kline::studies::analysis::NodeSettings;
use data::chart::kline::{
    AutoLevel, AutoStatus, ClusterSettings, HeatContrast, KlineStudy, MAX_CLUSTER_TICKS,
    MAX_CLUSTER_WINDOW_MS, MAX_LIQUIDITY_OPACITY_PERCENT, MAX_LIQUIDITY_WALL_MULTIPLE,
    MAX_TPO_VALUE_AREA_PERCENT, MAX_VOLUME_PROFILE_OPACITY_PERCENT,
    MAX_VOLUME_PROFILE_WIDTH_PERCENT, MIN_BIG_TRADES_THRESHOLD, MIN_LIQUIDITY_OPACITY_PERCENT,
    MIN_LIQUIDITY_WALL_MULTIPLE, MIN_TPO_VALUE_AREA_PERCENT, MIN_VOLUME_PROFILE_OPACITY_PERCENT,
    MIN_VOLUME_PROFILE_WIDTH_PERCENT, StudyDataSource, ThresholdMode, TpoAnchor, TpoColorConfig,
    VolumeProfileColorConfig, VolumeProfileSchedule, big_trades_step_count,
    big_trades_step_for_threshold, big_trades_threshold_at_step, big_trades_threshold_label,
};
use data::config::theme::ThemeColor;
use data::panel::liquidity::ICEBERG_CAVEAT;
use exchange::Timeframe;
use iced::{
    Element, Length,
    widget::{checkbox, column, container, pick_list, radio, text},
};

pub fn view(
    study: KlineStudy,
    basis: data::chart::Basis,
    theme_accents: ThemeAccents,
    tab: inspector::InspectorTab,
    auto_status: Option<AutoStatus>,
) -> Option<Element<'static, KlineStudy>> {
    if tab == inspector::InspectorTab::Source
        || (tab == inspector::InspectorTab::Inputs
            && matches!(
                study,
                KlineStudy::VolumeProfile {
                    schedule: VolumeProfileSchedule::VisibleRange,
                    ..
                }
            ))
    {
        return None;
    }

    Some(kline_study_config_view(
        &study,
        basis,
        theme_accents,
        tab,
        auto_status,
    ))
}

fn study_setting<'a, M>(
    label: impl iced::widget::text::IntoFragment<'a>,
    setting: impl Into<Element<'a, M>>,
) -> Element<'a, M>
where
    M: 'a,
{
    study_setting_with_title(crate::widget::text::body(label), setting)
}

fn study_setting_with_title<'a, M>(
    title: impl Into<Element<'a, M>>,
    setting: impl Into<Element<'a, M>>,
) -> Element<'a, M>
where
    M: 'a,
{
    let title: Element<'a, M> = title.into();
    let setting: Element<'a, M> = setting.into();
    InspectorSection::new(title, container(setting).width(Length::Fill))
        .with_modal_container()
        .into_element()
}

fn volume_profile_color_section<'a>(
    colors: VolumeProfileColorConfig,
    source: StudyDataSource,
    schedule: VolumeProfileSchedule,
    theme_accents: ThemeAccents,
    on_change: impl Fn(VolumeProfileColorConfig) -> KlineStudy + Copy + 'a,
) -> Element<'a, KlineStudy> {
    let controls = VolumeProfileColorConfig::color_specs_for_source(source, schedule)
        .iter()
        .filter_map(|spec| {
            let slot = spec.slot;
            let enabled = match slot {
                data::chart::kline::VolumeProfileColorSlot::NakedPoc => {
                    colors.show_poc || colors.show_npoc
                }
                data::chart::kline::VolumeProfileColorSlot::FilledPoc => colors.show_poc,
                _ => true,
            };

            if !enabled {
                return None;
            }

            let selected = colors.color_for(slot);
            let setting = study_color_setting(selected, theme_accents, move |color| {
                on_change(colors.with_color(slot, color))
            });

            Some(study_setting(spec.label, setting))
        });

    let mut sections = column![].spacing(inspector::MODAL_SECTION_SPACING);
    let display_picker = pick_list(
        PROFILE_DISPLAY_CHOICES,
        Some(colors.display),
        move |display| on_change(colors.with_display(display)),
    )
    .width(Length::Fill);
    sections = sections.push(study_setting("Display", display_picker));
    if matches!(
        schedule,
        VolumeProfileSchedule::Recurring { .. } | VolumeProfileSchedule::Session(_)
    ) {
        sections = sections.push(crate::widget::inspector::modal_container(
            poc_line_controls(colors.show_poc, colors.show_npoc, true, move |all, show| {
                on_change(colors.with_show_poc(all).with_show_npoc(show))
            }),
        ));
        sections = sections.push(crate::widget::inspector::modal_container(
            checkbox(colors.show_developing)
                .label("Developing POC and value area")
                .spacing(8)
                .text_size(crate::style::text_size::SECTION)
                .on_toggle(move |show| on_change(colors.with_show_developing(show)))
                .width(Length::Fill),
        ));
    }
    sections = sections.push(volume_nodes_section(colors, on_change));
    sections.extend(controls).into()
}

const PROFILE_DISPLAY_CHOICES: [ProfileDisplay; 4] = [
    ProfileDisplay::BuySell,
    ProfileDisplay::ValueArea,
    ProfileDisplay::Delta,
    ProfileDisplay::Values,
];
const NODE_HVN_PERCENT_CHOICES: [u8; 5] = [40, 50, 60, 70, 80];
const NODE_LVN_PERCENT_CHOICES: [u8; 5] = [15, 25, 35, 45, 55];

fn volume_nodes_section<'a>(
    colors: VolumeProfileColorConfig,
    on_change: impl Fn(VolumeProfileColorConfig) -> KlineStudy + Copy + 'a,
) -> Element<'a, KlineStudy> {
    let nodes = colors.nodes;
    let toggle = checkbox(nodes.enabled)
        .label("HVN/LVN volume nodes")
        .spacing(8)
        .text_size(crate::style::text_size::SECTION)
        .on_toggle(move |enabled| on_change(colors.with_nodes(NodeSettings { enabled, ..nodes })))
        .width(Length::Fill);
    let mut controls = column![toggle].spacing(8);
    if nodes.enabled {
        let hvn = pick_list(
            NODE_HVN_PERCENT_CHOICES,
            Some(nodes.hvn_percent),
            move |hvn_percent| {
                on_change(colors.with_nodes(NodeSettings {
                    hvn_percent,
                    ..nodes
                }))
            },
        );
        let lvn = pick_list(
            NODE_LVN_PERCENT_CHOICES,
            Some(nodes.lvn_percent),
            move |lvn_percent| {
                on_change(colors.with_nodes(NodeSettings {
                    lvn_percent,
                    ..nodes
                }))
            },
        );
        controls = controls.push(
            container(
                column![
                    study_setting("HVN, % of peak volume", hvn),
                    study_setting("LVN, % of the lower neighbouring node", lvn),
                ]
                .spacing(8),
            )
            .padding(iced::Padding::default().left(24)),
        );
    }
    crate::widget::inspector::modal_container(controls)
}

pub fn poc_line_controls<'a, M: Clone + 'a>(
    show_poc: bool,
    show_npoc: bool,
    enabled: bool,
    on_change: impl Fn(bool, bool) -> M + Copy + 'a,
) -> Element<'a, M> {
    let shown = show_poc || show_npoc;
    let toggle = checkbox(shown)
        .label("Show POC lines")
        .spacing(8)
        .text_size(crate::style::text_size::SECTION)
        .on_toggle_maybe(enabled.then_some(move |show| on_change(show, show)))
        .width(Length::Fill);
    let mut controls = column![toggle].spacing(8);
    if shown && enabled {
        controls = controls.push(
            container(
                column![
                    radio("All", true, Some(show_poc), move |all| on_change(all, true)),
                    radio("Untouched only", false, Some(show_poc), move |all| {
                        on_change(all, true)
                    }),
                ]
                .spacing(8),
            )
            .padding(iced::Padding::default().left(24)),
        );
    }
    controls.into()
}

fn volume_profile_width_section<'a>(
    width_percent: u8,
    reserved_area: &'static str,
    on_change: impl Fn(u8) -> KlineStudy + Copy + 'a,
) -> Element<'a, KlineStudy> {
    let width_percent = width_percent.clamp(
        MIN_VOLUME_PROFILE_WIDTH_PERCENT,
        MAX_VOLUME_PROFILE_WIDTH_PERCENT,
    );
    let control = classic_slider_row(
        None,
        f32::from(MIN_VOLUME_PROFILE_WIDTH_PERCENT)..=f32::from(MAX_VOLUME_PROFILE_WIDTH_PERCENT),
        f32::from(width_percent),
        move |new_width| {
            on_change(new_width.round().clamp(
                f32::from(MIN_VOLUME_PROFILE_WIDTH_PERCENT),
                f32::from(MAX_VOLUME_PROFILE_WIDTH_PERCENT),
            ) as u8)
        },
        move |value| format!("{value:.0}% {reserved_area}"),
        Some(5.0),
    );

    study_setting("Width", control)
}

fn volume_profile_opacity_section<'a>(
    opacity_percent: u8,
    on_change: impl Fn(u8) -> KlineStudy + Copy + 'a,
) -> Element<'a, KlineStudy> {
    let opacity_percent = opacity_percent.clamp(
        MIN_VOLUME_PROFILE_OPACITY_PERCENT,
        MAX_VOLUME_PROFILE_OPACITY_PERCENT,
    );
    let control = classic_slider_row(
        None,
        f32::from(MIN_VOLUME_PROFILE_OPACITY_PERCENT)
            ..=f32::from(MAX_VOLUME_PROFILE_OPACITY_PERCENT),
        f32::from(opacity_percent),
        move |new_opacity| {
            on_change(new_opacity.round().clamp(
                f32::from(MIN_VOLUME_PROFILE_OPACITY_PERCENT),
                f32::from(MAX_VOLUME_PROFILE_OPACITY_PERCENT),
            ) as u8)
        },
        |value| format!("{value:.0}%"),
        Some(5.0),
    );

    study_setting("Opacity", control)
}

fn big_trades_color_settings<'a>(
    buy_color: ThemeColor,
    sell_color: ThemeColor,
    theme_accents: ThemeAccents,
    on_change: impl Fn(ThemeColor, ThemeColor) -> KlineStudy + Copy + 'a,
) -> Element<'a, KlineStudy> {
    column![
        study_setting(
            "Buy bubbles",
            study_color_setting(buy_color, theme_accents, move |color| {
                on_change(color, sell_color)
            }),
        ),
        study_setting(
            "Sell bubbles",
            study_color_setting(sell_color, theme_accents, move |color| {
                on_change(buy_color, color)
            }),
        ),
    ]
    .spacing(inspector::MODAL_SECTION_SPACING)
    .into()
}

/// Every field of a big trades study, so each control writes the whole study back.
#[derive(Clone, Copy)]
struct BigTradesSettings {
    threshold: u64,
    mode: ThresholdMode,
    show_size_text: bool,
    radius_scale: Option<i32>,
    buy_color: ThemeColor,
    sell_color: ThemeColor,
    visible: bool,
    cluster: ClusterSettings,
}

impl BigTradesSettings {
    fn study(self) -> KlineStudy {
        KlineStudy::BigTrades {
            threshold: self.threshold,
            mode: self.mode,
            show_size_text: self.show_size_text,
            radius_scale: self.radius_scale,
            buy_color: self.buy_color,
            sell_color: self.sell_color,
            visible: self.visible,
            cluster: self.cluster,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeChoice {
    Fixed,
    Auto(AutoLevel),
}

impl ModeChoice {
    const ALL: [Self; 4] = [
        Self::Fixed,
        Self::Auto(AutoLevel::Low),
        Self::Auto(AutoLevel::Medium),
        Self::Auto(AutoLevel::Strong),
    ];

    fn of(mode: ThresholdMode) -> Self {
        match mode {
            ThresholdMode::Fixed => Self::Fixed,
            ThresholdMode::Auto(level) => Self::Auto(level),
        }
    }

    fn mode(self) -> ThresholdMode {
        match self {
            Self::Fixed => ThresholdMode::Fixed,
            Self::Auto(level) => ThresholdMode::Auto(level),
        }
    }
}

impl std::fmt::Display for ModeChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed => write!(formatter, "Fixed"),
            Self::Auto(level) => write!(formatter, "Auto {}", level.label()),
        }
    }
}

fn big_trades_threshold_slider<'a>(settings: BigTradesSettings) -> Element<'a, KlineStudy> {
    classic_slider_row(
        Some(text("Size filter")),
        0..=big_trades_step_count().saturating_sub(1) as u32,
        big_trades_step_for_threshold(settings.threshold) as u32,
        move |step| {
            BigTradesSettings {
                threshold: big_trades_threshold_at_step(step as usize),
                ..settings
            }
            .study()
        },
        |step| big_trades_threshold_label(big_trades_threshold_at_step(*step as usize)),
        Some(1),
    )
}

fn big_trades_auto_notes<'a>(
    level: AutoLevel,
    fixed: u64,
    status: Option<AutoStatus>,
) -> Element<'a, KlineStudy> {
    let mut notes = column![
        crate::widget::text::body(format!("About {} bubbles per hour", level.per_hour())),
        crate::widget::text::body(format!(
            "The lowest limit is ${}.",
            data::util::abbr_large_numbers(MIN_BIG_TRADES_THRESHOLD as f64)
        )),
    ]
    .spacing(8);
    if let Some(AutoStatus::Learning {
        covered_hours,
        samples,
    }) = status
    {
        notes = notes.push(crate::widget::text::body(format!(
            "Learning: {covered_hours:.1} of 2 hours, {samples} of 1,000 trade groups. Until then bubbles use a first estimate, or ${} with under 5 minutes of trades.",
            data::util::abbr_large_numbers(fixed as f64)
        )));
    }
    notes.into()
}

fn big_trades_inputs<'a>(
    settings: BigTradesSettings,
    auto_status: Option<AutoStatus>,
) -> Element<'a, KlineStudy> {
    let mode_picker = pick_list(
        ModeChoice::ALL,
        Some(ModeChoice::of(settings.mode)),
        move |choice: ModeChoice| {
            BigTradesSettings {
                mode: choice.mode(),
                ..settings
            }
            .study()
        },
    );
    let mut inputs =
        column![study_setting("Mode", mode_picker)].spacing(inspector::MODAL_SECTION_SPACING);
    match settings.mode {
        ThresholdMode::Fixed => inputs = inputs.push(big_trades_threshold_slider(settings)),
        ThresholdMode::Auto(level) => {
            inputs = inputs.push(big_trades_auto_notes(
                level,
                settings.threshold,
                auto_status,
            ));
        }
    }

    // Auto measures clusters, so the checkbox is on and cannot be turned off.
    let auto = matches!(settings.mode, ThresholdMode::Auto(_));
    let cluster = settings.cluster;
    let clustering = cluster.enabled || auto;
    let on_cluster_change = move |cluster| {
        BigTradesSettings {
            cluster,
            ..settings
        }
        .study()
    };
    let toggle = checkbox(clustering).label("Cluster nearby trades");
    let toggle = if auto {
        toggle
    } else {
        toggle.on_toggle(move |enabled| on_cluster_change(ClusterSettings { enabled, ..cluster }))
    };
    let mut cluster_controls = column![toggle].spacing(8);
    if auto {
        cluster_controls =
            cluster_controls.push(crate::widget::text::body("Auto turns clustering on."));
    }
    if clustering {
        cluster_controls = cluster_controls
            .push(classic_slider_row(
                Some(crate::widget::text::body("Within")),
                50..=MAX_CLUSTER_WINDOW_MS,
                cluster.window_ms,
                move |window_ms| {
                    on_cluster_change(ClusterSettings {
                        window_ms,
                        ..cluster
                    })
                },
                |value| format!("{value} ms"),
                Some(50),
            ))
            .push(classic_slider_row(
                Some(crate::widget::text::body("Price reach")),
                0..=MAX_CLUSTER_TICKS,
                cluster.ticks,
                move |ticks| on_cluster_change(ClusterSettings { ticks, ..cluster }),
                |value| format!("{value} ticks"),
                Some(1),
            ))
            .push(
                checkbox(cluster.pie)
                    .label("Pie for buy and sell in one spot")
                    .on_toggle(move |pie| on_cluster_change(ClusterSettings { pie, ..cluster })),
            );
    }
    let cluster_section = study_setting("Clustering", cluster_controls);

    let on_radius_change = move |radius_scale| {
        BigTradesSettings {
            radius_scale,
            ..settings
        }
        .study()
    };
    let mut radius_controls = column![
        checkbox(settings.radius_scale.is_some())
            .label("Dynamic circle radius")
            .on_toggle(move |dynamic| on_radius_change(dynamic.then_some(100))),
    ]
    .spacing(8);
    if let Some(scale) = settings.radius_scale {
        radius_controls = radius_controls.push(classic_slider_row(
            Some(crate::widget::text::body("Circle radius scaling")),
            10..=200,
            scale,
            move |value| on_radius_change(Some(value)),
            |value| format!("{}%", value),
            Some(10),
        ));
    }
    radius_controls = radius_controls.push(
        checkbox(settings.show_size_text)
            .label("Show size in bubbles")
            .on_toggle(move |show_size_text| {
                BigTradesSettings {
                    show_size_text,
                    ..settings
                }
                .study()
            }),
    );
    let radius_section = study_setting("Visualization", radius_controls);

    column![inputs, radius_section, cluster_section]
        .spacing(inspector::MODAL_SECTION_SPACING)
        .into()
}

fn kline_study_config_view<'a>(
    study: &KlineStudy,
    basis: data::chart::Basis,
    theme_accents: ThemeAccents,
    tab: inspector::InspectorTab,
    auto_status: Option<AutoStatus>,
) -> Element<'a, KlineStudy> {
    match study {
        KlineStudy::VolumeProfile {
            source,
            schedule,
            colors,
            width_percent,
            opacity_percent,
            visible,
        } => {
            let schedule = *schedule;
            let source = *source;
            let colors = *colors;
            let width_percent = *width_percent;
            let opacity_percent = *opacity_percent;
            let visible = *visible;

            if matches!(schedule, VolumeProfileSchedule::Recurring { .. }) && !basis.is_time() {
                return iced::widget::center(text(
                    "Recurring volume profiles require a time-based chart",
                ))
                .into();
            }
            if matches!(schedule, VolumeProfileSchedule::Session(_)) && !study.is_available(basis) {
                return iced::widget::center(text(
                    "The New York session profile needs a time chart of 30 minutes or less",
                ))
                .into();
            }

            match tab {
                inspector::InspectorTab::Inputs => {
                    let VolumeProfileSchedule::Recurring { interval } = schedule else {
                        return column![].into();
                    };
                    let intervals = VolumeProfileSchedule::recurring_intervals_for(basis);
                    let interval_control: Element<'_, KlineStudy> = if intervals.is_empty() {
                        text("No recurring interval is at least 4x the chart timeframe").into()
                    } else {
                        let selected_interval = intervals.contains(&interval).then_some(interval);
                        pick_list(intervals, selected_interval, move |new_interval| {
                            KlineStudy::VolumeProfile {
                                source,
                                schedule: VolumeProfileSchedule::Recurring {
                                    interval: new_interval,
                                },
                                colors,
                                width_percent,
                                opacity_percent,
                                visible,
                            }
                        })
                        .width(Length::Fill)
                        .into()
                    };

                    column![study_setting("Interval", interval_control)]
                        .spacing(inspector::MODAL_SECTION_SPACING)
                        .into()
                }
                inspector::InspectorTab::Style => {
                    let reserved_area = match schedule {
                        VolumeProfileSchedule::VisibleRange => "of the chart width",
                        VolumeProfileSchedule::Recurring { .. } => "of each profile interval",
                        VolumeProfileSchedule::Session(_) => "of each session",
                    };
                    let width_section = volume_profile_width_section(
                        width_percent,
                        reserved_area,
                        move |width_percent| KlineStudy::VolumeProfile {
                            source,
                            schedule,
                            colors,
                            width_percent,
                            opacity_percent,
                            visible,
                        },
                    );
                    let opacity_section =
                        volume_profile_opacity_section(opacity_percent, move |opacity_percent| {
                            KlineStudy::VolumeProfile {
                                source,
                                schedule,
                                colors,
                                width_percent,
                                opacity_percent,
                                visible,
                            }
                        });
                    let color_section = volume_profile_color_section(
                        colors,
                        source,
                        schedule,
                        theme_accents,
                        move |colors| KlineStudy::VolumeProfile {
                            source,
                            schedule,
                            colors,
                            width_percent,
                            opacity_percent,
                            visible,
                        },
                    );

                    column![width_section, opacity_section, color_section]
                        .spacing(inspector::MODAL_SECTION_SPACING)
                        .into()
                }
                inspector::InspectorTab::Source => unreachable!(),
            }
        }
        KlineStudy::BigTrades {
            threshold,
            mode,
            show_size_text,
            radius_scale,
            buy_color,
            sell_color,
            visible,
            cluster,
        } => {
            let settings = BigTradesSettings {
                threshold: *threshold,
                mode: *mode,
                show_size_text: *show_size_text,
                radius_scale: *radius_scale,
                buy_color: *buy_color,
                sell_color: *sell_color,
                visible: *visible,
                cluster: *cluster,
            };
            match tab {
                inspector::InspectorTab::Inputs => big_trades_inputs(settings, auto_status),
                inspector::InspectorTab::Style => big_trades_color_settings(
                    settings.buy_color,
                    settings.sell_color,
                    theme_accents,
                    move |buy_color, sell_color| {
                        BigTradesSettings {
                            buy_color,
                            sell_color,
                            ..settings
                        }
                        .study()
                    },
                ),
                inspector::InspectorTab::Source => column![].into(),
            }
        }
        KlineStudy::Liquidity {
            visible,
            opacity_percent,
            range_bps,
            contrast,
            show_walls,
            show_icebergs,
            wall_multiple,
        } => liquidity_study_config_view(
            LiquiditySettings {
                visible: *visible,
                opacity_percent: *opacity_percent,
                range_bps: *range_bps,
                contrast: *contrast,
                show_walls: *show_walls,
                show_icebergs: *show_icebergs,
                wall_multiple: *wall_multiple,
            },
            tab,
        ),
        KlineStudy::TpoProfile { .. } => tpo_study_config_view(*study, basis, theme_accents, tab),
    }
}

const LIQUIDITY_HELP: &str =
    "Starts when switched on. Earlier order book history is not available.";

/// Every field of a liquidity study, so each control writes the whole study back.
#[derive(Clone, Copy)]
struct LiquiditySettings {
    visible: bool,
    opacity_percent: u8,
    range_bps: u16,
    contrast: HeatContrast,
    show_walls: bool,
    show_icebergs: bool,
    wall_multiple: u8,
}

impl LiquiditySettings {
    fn study(self) -> KlineStudy {
        KlineStudy::Liquidity {
            visible: self.visible,
            opacity_percent: self.opacity_percent,
            range_bps: self.range_bps,
            contrast: self.contrast,
            show_walls: self.show_walls,
            show_icebergs: self.show_icebergs,
            wall_multiple: self.wall_multiple,
        }
    }
}

/// Half the total price span the heatmap covers on each side of the mid, in basis points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiquidityRangeChoice(u16);

impl std::fmt::Display for LiquidityRangeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self.0 {
            25 => "0.25%",
            50 => "0.5%",
            100 => "1%",
            200 => "2%",
            500 => "5%",
            other => return write!(f, "{}%", f64::from(other) / 100.0),
        };
        f.write_str(label)
    }
}

const LIQUIDITY_RANGE_OPTIONS: [LiquidityRangeChoice; 5] = [
    LiquidityRangeChoice(25),
    LiquidityRangeChoice(50),
    LiquidityRangeChoice(100),
    LiquidityRangeChoice(200),
    LiquidityRangeChoice(500),
];

const LIQUIDITY_CONTRAST_OPTIONS: [HeatContrast; 2] = [HeatContrast::Auto, HeatContrast::Linear];

fn liquidity_study_config_view<'a>(
    settings: LiquiditySettings,
    tab: inspector::InspectorTab,
) -> Element<'a, KlineStudy> {
    match tab {
        inspector::InspectorTab::Inputs => {
            let range = pick_list(
                LIQUIDITY_RANGE_OPTIONS,
                Some(LiquidityRangeChoice(settings.range_bps)),
                move |choice: LiquidityRangeChoice| {
                    LiquiditySettings {
                        range_bps: choice.0,
                        ..settings
                    }
                    .study()
                },
            )
            .width(Length::Fill);
            let walls =
                checkbox(settings.show_walls)
                    .label("Show walls")
                    .on_toggle(move |show_walls| {
                        LiquiditySettings {
                            show_walls,
                            ..settings
                        }
                        .study()
                    });
            let icebergs = checkbox(settings.show_icebergs)
                .label("Show iceberg candidates")
                .on_toggle(move |show_icebergs| {
                    LiquiditySettings {
                        show_icebergs,
                        ..settings
                    }
                    .study()
                });
            let mut items: Vec<Element<'a, KlineStudy>> = vec![
                study_setting("Range", range),
                study_setting("Walls and icebergs", column![walls, icebergs].spacing(8)),
            ];
            if settings.show_walls {
                let size = classic_slider_row(
                    None,
                    f32::from(MIN_LIQUIDITY_WALL_MULTIPLE)..=f32::from(MAX_LIQUIDITY_WALL_MULTIPLE),
                    f32::from(
                        settings
                            .wall_multiple
                            .clamp(MIN_LIQUIDITY_WALL_MULTIPLE, MAX_LIQUIDITY_WALL_MULTIPLE),
                    ),
                    move |value| {
                        LiquiditySettings {
                            wall_multiple: value.round().clamp(
                                f32::from(MIN_LIQUIDITY_WALL_MULTIPLE),
                                f32::from(MAX_LIQUIDITY_WALL_MULTIPLE),
                            ) as u8,
                            ..settings
                        }
                        .study()
                    },
                    |value| format!("{value:.0}x median"),
                    Some(1.0),
                );
                items.push(study_setting("Wall size", size));
            }
            if settings.show_icebergs {
                items.push(
                    text(ICEBERG_CAVEAT)
                        .size(crate::style::text_size::SMALL)
                        .into(),
                );
            }
            items.push(
                text(LIQUIDITY_HELP)
                    .size(crate::style::text_size::SMALL)
                    .into(),
            );
            column(items)
                .spacing(inspector::MODAL_SECTION_SPACING)
                .into()
        }
        inspector::InspectorTab::Style => {
            let opacity = classic_slider_row(
                None,
                f32::from(MIN_LIQUIDITY_OPACITY_PERCENT)..=f32::from(MAX_LIQUIDITY_OPACITY_PERCENT),
                f32::from(
                    settings
                        .opacity_percent
                        .clamp(MIN_LIQUIDITY_OPACITY_PERCENT, MAX_LIQUIDITY_OPACITY_PERCENT),
                ),
                move |value| {
                    LiquiditySettings {
                        opacity_percent: value.round().clamp(
                            f32::from(MIN_LIQUIDITY_OPACITY_PERCENT),
                            f32::from(MAX_LIQUIDITY_OPACITY_PERCENT),
                        ) as u8,
                        ..settings
                    }
                    .study()
                },
                |value| format!("{value:.0}%"),
                Some(5.0),
            );
            let contrast = pick_list(
                LIQUIDITY_CONTRAST_OPTIONS,
                Some(settings.contrast),
                move |contrast: HeatContrast| {
                    LiquiditySettings {
                        contrast,
                        ..settings
                    }
                    .study()
                },
            )
            .width(Length::Fill);
            column![
                study_setting("Opacity", opacity),
                study_setting("Contrast", contrast),
            ]
            .spacing(inspector::MODAL_SECTION_SPACING)
            .into()
        }
        inspector::InspectorTab::Source => column![].into(),
    }
}

/// One entry of the "Merge sessions" picker; 1 is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TpoMergeChoice(u8);

impl std::fmt::Display for TpoMergeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 <= 1 {
            write!(f, "Off")
        } else {
            write!(f, "{} sessions", self.0)
        }
    }
}

const TPO_MERGE_OPTIONS: [TpoMergeChoice; 4] = [
    TpoMergeChoice(1),
    TpoMergeChoice(2),
    TpoMergeChoice(3),
    TpoMergeChoice(5),
];

fn tpo_study_config_view<'a>(
    study: KlineStudy,
    basis: data::chart::Basis,
    theme_accents: ThemeAccents,
    tab: inspector::InspectorTab,
) -> Element<'a, KlineStudy> {
    let KlineStudy::TpoProfile {
        source,
        anchor,
        letter_period,
        value_area_percent,
        merge_sessions,
        split_periods,
        colors,
        visible,
    } = study
    else {
        unreachable!();
    };

    if !basis.is_time() {
        return iced::widget::center(text("TPO profiles require a time-based chart")).into();
    }

    match tab {
        inspector::InspectorTab::Inputs => {
            let anchor_picker = pick_list(TpoAnchor::ALL, Some(anchor), move |anchor| {
                KlineStudy::TpoProfile {
                    source,
                    anchor,
                    letter_period,
                    value_area_percent,
                    merge_sessions,
                    split_periods,
                    colors,
                    visible,
                }
            })
            .width(Length::Fill);

            let periods = [
                Timeframe::M15,
                Timeframe::M30,
                Timeframe::H1,
                Timeframe::H2,
                Timeframe::H4,
            ];
            let period_picker = pick_list(periods, Some(letter_period), move |period| {
                KlineStudy::TpoProfile {
                    source,
                    anchor,
                    letter_period: period,
                    value_area_percent,
                    merge_sessions,
                    split_periods,
                    colors,
                    visible,
                }
            })
            .width(Length::Fill);

            let value_area_target = classic_slider_row(
                Some(text("% of TPOs")),
                f32::from(MIN_TPO_VALUE_AREA_PERCENT)..=f32::from(MAX_TPO_VALUE_AREA_PERCENT),
                f32::from(
                    value_area_percent
                        .clamp(MIN_TPO_VALUE_AREA_PERCENT, MAX_TPO_VALUE_AREA_PERCENT),
                ),
                move |value| KlineStudy::TpoProfile {
                    source,
                    anchor,
                    letter_period,
                    value_area_percent: (value.round() as u8)
                        .clamp(MIN_TPO_VALUE_AREA_PERCENT, MAX_TPO_VALUE_AREA_PERCENT),
                    merge_sessions,
                    split_periods,
                    colors,
                    visible,
                },
                |value| format!("{value:.0}%"),
                Some(5.0),
            );

            let merge_picker = pick_list(
                TPO_MERGE_OPTIONS,
                Some(TpoMergeChoice(merge_sessions)),
                move |choice: TpoMergeChoice| KlineStudy::TpoProfile {
                    source,
                    anchor,
                    letter_period,
                    value_area_percent,
                    merge_sessions: choice.0,
                    split_periods,
                    colors,
                    visible,
                },
            )
            .width(Length::Fill);

            let split_toggle = checkbox(split_periods)
                .label("Split into periods")
                .spacing(8)
                .text_size(crate::style::text_size::SECTION)
                .on_toggle(move |split_periods| KlineStudy::TpoProfile {
                    source,
                    anchor,
                    letter_period,
                    value_area_percent,
                    merge_sessions,
                    split_periods,
                    colors,
                    visible,
                });

            column![
                study_setting("Anchor (UTC)", anchor_picker),
                study_setting("Bracket duration", period_picker),
                study_setting("Value area target", value_area_target),
                study_setting("Merge sessions", merge_picker),
                split_toggle,
            ]
            .spacing(inspector::MODAL_SECTION_SPACING)
            .into()
        }
        inspector::InspectorTab::Style => {
            let color_controls = [
                (TpoColorSlot::ValueAreaCells, "Value area"),
                (TpoColorSlot::OutsideValueArea, "Outside value area"),
                (TpoColorSlot::Poc, "POC"),
                (TpoColorSlot::InitialBalance, "Initial balance"),
                (TpoColorSlot::SinglePrint, "Single print"),
                (TpoColorSlot::PoorExtremes, "Poor high/low"),
            ]
            .into_iter()
            .map(|(slot, label)| {
                let enabled = match slot {
                    TpoColorSlot::OutsideValueArea | TpoColorSlot::ValueAreaCells => true,
                    TpoColorSlot::Poc => colors.show_poc,
                    TpoColorSlot::InitialBalance => colors.show_initial_balance,
                    TpoColorSlot::SinglePrint => colors.show_single_print,
                    TpoColorSlot::PoorExtremes => colors.show_poor_high || colors.show_poor_low,
                };
                if !enabled {
                    return crate::widget::inspector::modal_container(tpo_visibility_toggle(
                        study, label, slot,
                    ));
                }

                let selected = tpo_color_for(colors, slot);
                let setting = study_color_setting(selected, theme_accents, move |color| {
                    KlineStudy::TpoProfile {
                        source,
                        anchor,
                        letter_period,
                        value_area_percent,
                        merge_sessions,
                        split_periods,
                        colors: tpo_color_with(colors, slot, color),
                        visible,
                    }
                });
                let title = match slot {
                    TpoColorSlot::OutsideValueArea | TpoColorSlot::ValueAreaCells => {
                        crate::widget::text::body(label).into()
                    }
                    TpoColorSlot::Poc
                    | TpoColorSlot::InitialBalance
                    | TpoColorSlot::SinglePrint
                    | TpoColorSlot::PoorExtremes => tpo_visibility_toggle(study, label, slot),
                };
                study_setting_with_title(title, setting)
            })
            .collect::<Vec<_>>();

            column![column(color_controls).spacing(8)]
                .spacing(inspector::MODAL_SECTION_SPACING)
                .into()
        }
        inspector::InspectorTab::Source => column![].into(),
    }
}

#[derive(Debug, Clone, Copy)]
enum TpoColorSlot {
    OutsideValueArea,
    Poc,
    ValueAreaCells,
    InitialBalance,
    SinglePrint,
    PoorExtremes,
}

fn tpo_color_for(colors: TpoColorConfig, slot: TpoColorSlot) -> data::config::theme::ThemeColor {
    match slot {
        TpoColorSlot::OutsideValueArea => colors.letters,
        TpoColorSlot::Poc => colors.poc,
        TpoColorSlot::ValueAreaCells => colors.value_area,
        TpoColorSlot::InitialBalance => colors.initial_balance,
        TpoColorSlot::SinglePrint => colors.single_print,
        TpoColorSlot::PoorExtremes => colors.poor_high,
    }
}

fn tpo_color_with(
    colors: TpoColorConfig,
    slot: TpoColorSlot,
    color: data::config::theme::ThemeColor,
) -> TpoColorConfig {
    match slot {
        TpoColorSlot::OutsideValueArea => TpoColorConfig {
            letters: color,
            ..colors
        },
        TpoColorSlot::Poc => TpoColorConfig {
            poc: color,
            ..colors
        },
        TpoColorSlot::ValueAreaCells => TpoColorConfig {
            value_area: color,
            ..colors
        },
        TpoColorSlot::InitialBalance => TpoColorConfig {
            initial_balance: color,
            ..colors
        },
        TpoColorSlot::SinglePrint => TpoColorConfig {
            single_print: color,
            ..colors
        },
        TpoColorSlot::PoorExtremes => TpoColorConfig {
            poor_high: color,
            poor_low: color,
            ..colors
        },
    }
}

fn tpo_visibility_toggle<'a>(
    study: KlineStudy,
    label: &'static str,
    slot: TpoColorSlot,
) -> Element<'a, KlineStudy> {
    let KlineStudy::TpoProfile { colors, .. } = study else {
        unreachable!();
    };

    let enabled = match slot {
        TpoColorSlot::Poc => colors.show_poc,
        TpoColorSlot::InitialBalance => colors.show_initial_balance,
        TpoColorSlot::SinglePrint => colors.show_single_print,
        TpoColorSlot::PoorExtremes => colors.show_poor_high || colors.show_poor_low,
        TpoColorSlot::OutsideValueArea | TpoColorSlot::ValueAreaCells => unreachable!(),
    };

    checkbox(enabled)
        .label(label)
        .spacing(8)
        .text_size(crate::style::text_size::SECTION)
        .on_toggle(move |enabled| {
            let mut study = study;
            let KlineStudy::TpoProfile { colors, .. } = &mut study else {
                unreachable!();
            };

            *colors = match slot {
                TpoColorSlot::Poc => colors.with_show_poc(enabled),
                TpoColorSlot::InitialBalance => colors.with_show_initial_balance(enabled),
                TpoColorSlot::SinglePrint => colors.with_show_single_print(enabled),
                TpoColorSlot::PoorExtremes => colors.with_show_poor_extremes(enabled),
                TpoColorSlot::OutsideValueArea | TpoColorSlot::ValueAreaCells => unreachable!(),
            };

            study
        })
        .width(Length::Fill)
        .into()
}

fn study_color_setting<'a>(
    color: data::config::theme::ThemeColor,
    theme_accents: ThemeAccents,
    on_change: impl Fn(data::config::theme::ThemeColor) -> KlineStudy + Copy + 'a,
) -> Element<'a, KlineStudy> {
    let selected = color;
    let accents = crate::widget::theme_color_control(selected, theme_accents, move |accent| {
        on_change(data::config::theme::ThemeColor::with_accent(
            selected.role,
            accent,
            selected.shade,
        ))
    });
    let shades = pick_list(
        data::config::theme::ThemeColorShade::ALL,
        Some(selected.shade),
        move |shade| {
            on_change(data::config::theme::ThemeColor::with_accent(
                selected.role,
                selected.accent,
                shade,
            ))
        },
    )
    .width(Length::Fill);
    column![accents, shades].spacing(4).into()
}
