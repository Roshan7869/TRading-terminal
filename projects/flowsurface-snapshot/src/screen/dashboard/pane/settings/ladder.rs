use super::{Message, sync_all_button};
use crate::{
    style, tooltip,
    widget::{
        classic_slider_row,
        inspector::{InspectorContent, InspectorSection},
    },
};
use data::layout::pane::VisualConfig;
use data::panel::ladder;
use data::panel::liquidity::{ICEBERG_CAVEAT, PullWindow};
use exchange::unit::qty::Qty;
use iced::{
    Alignment,
    widget::{
        button, checkbox, column, radio, row, space, text, tooltip::Position as TooltipPosition,
    },
};
use std::time::Duration;

pub const BOOK_CHANGES_TOOLTIP: &str = "Shows inferred net resting-quantity deltas per aggregated price level between consecutive synced depth updates.";

pub fn ladder_cfg_view<'a>(cfg: ladder::Config) -> InspectorContent<'a, Message> {
    let display_options = {
        let spread = checkbox(cfg.show_spread)
            .label("Show Spread")
            .on_toggle(move |value| Message::VisualConfigChanged {
                config: VisualConfig::Ladder(ladder::Config {
                    show_spread: value,
                    ..cfg
                }),
                sync_all: false,
            });

        let chase_tracker = checkbox(cfg.show_chase_tracker)
            .label("Show Chase Tracker")
            .on_toggle(move |value| Message::VisualConfigChanged {
                config: VisualConfig::Ladder(ladder::Config {
                    show_chase_tracker: value,
                    ..cfg
                }),
                sync_all: false,
            });

        let book_changes = checkbox(cfg.show_book_changes)
            .label("Show Inferred Book Changes")
            .on_toggle(move |value| Message::VisualConfigChanged {
                config: VisualConfig::Ladder(ladder::Config {
                    show_book_changes: value,
                    ..cfg
                }),
                sync_all: false,
            });

        column![
            column![
                spread,
                row![
                    chase_tracker,
                    tooltip(
                        button("i").style(style::button::info),
                        Some("Highlights consecutive best-price moves and fades when momentum stalls.\nCalculated using raw ungrouped data."),
                        TooltipPosition::Left,
                    )
                ]
                .align_y(Alignment::Center)
                .spacing(4),
                row![
                    book_changes,
                    tooltip(
                        button("i").style(style::button::info),
                        Some(BOOK_CHANGES_TOOLTIP),
                        TooltipPosition::Left,
                    )
                ]
                .align_y(Alignment::Center)
                .spacing(4)
            ]
            .spacing(4)
        ]
        .spacing(8)
    };

    let changed = |config: ladder::Config| Message::VisualConfigChanged {
        config: VisualConfig::Ladder(config),
        sync_all: false,
    };
    let info = |note: &'static str| {
        tooltip(
            button("i").style(style::button::info),
            Some(note),
            TooltipPosition::Left,
        )
    };

    let mut pull_windows = row![].spacing(12);
    for window in PullWindow::ALL {
        pull_windows = pull_windows.push(radio(
            window.to_string(),
            window,
            Some(cfg.pull_window),
            move |pull_window| {
                changed(ladder::Config {
                    pull_window,
                    ..cfg
                })
            },
        ));
    }

    let mut liquidity = column![
        row![
            checkbox(cfg.show_pull_stack)
                .label("Pulling and stacking")
                .on_toggle(move |show_pull_stack| changed(ladder::Config {
                    show_pull_stack,
                    ..cfg
                })),
            info(
                "Displayed quantity added and removed per price over the window.\nRemoved without a matching trade is marked ~ as pulled (inferred)."
            )
        ]
        .align_y(Alignment::Center)
        .spacing(4),
    ]
    .spacing(8);
    if cfg.show_pull_stack {
        liquidity = liquidity.push(pull_windows);
    }
    liquidity = liquidity
        .push(
            row![
                checkbox(cfg.show_icebergs)
                    .label("Iceberg candidates")
                    .on_toggle(move |show_icebergs| changed(ladder::Config {
                        show_icebergs,
                        ..cfg
                    })),
                info(ICEBERG_CAVEAT)
            ]
            .align_y(Alignment::Center)
            .spacing(4),
        )
        .push(
            row![
                checkbox(cfg.show_liquidity_summary)
                    .label("Near and far liquidity")
                    .on_toggle(move |show_liquidity_summary| changed(ladder::Config {
                        show_liquidity_summary,
                        ..cfg
                    })),
                info(
                    "Depth near mid and in the next band, balance (bid-ask)/(bid+ask),\nand the near share held by the three largest levels.\nn/a where the received book stops short."
                )
            ]
            .align_y(Alignment::Center)
            .spacing(4),
        );
    if cfg.show_liquidity_summary {
        liquidity = liquidity
            .push(classic_slider_row(
                Some(text("Near")),
                1.0..=50.0,
                cfg.near_bps as f32,
                move |value| {
                    let near_bps = value as u32;
                    changed(ladder::Config {
                        near_bps,
                        far_bps: cfg.far_bps.max(near_bps + 1),
                        ..cfg
                    })
                },
                |value| format!("{} bp", *value as u32),
                Some(1.0),
            ))
            .push(classic_slider_row(
                Some(text("Far")),
                2.0..=200.0,
                cfg.far_bps as f32,
                move |value| {
                    changed(ladder::Config {
                        far_bps: (value as u32).max(cfg.near_bps + 1),
                        ..cfg
                    })
                },
                |value| format!("{} bp", *value as u32),
                Some(1.0),
            ));
    }

    let min_trade_qty = cfg.min_trade_qty.to_f32_lossy().max(0.0);
    let min_trade_slider = classic_slider_row(
        Some(text("Min trade qty")),
        0.0..=500.0,
        min_trade_qty.min(500.0),
        move |value| {
            let min_trade_qty = if value > 0.0 {
                Qty::from_f64(value as f64)
            } else {
                Qty::ZERO
            };
            Message::VisualConfigChanged {
                config: VisualConfig::Ladder(ladder::Config {
                    min_trade_qty,
                    ..cfg
                }),
                sync_all: false,
            }
        },
        |value| {
            if *value <= 0.0 {
                "Off".to_string()
            } else {
                format!(">= {}", data::util::abbr_large_numbers(*value as f64))
            }
        },
        Some(0.5),
    );

    let retention_minutes = (cfg.trade_retention.as_secs_f32() / 60.0).max(1.0);
    let retention_slider = classic_slider_row(
        Some(text("Keep trades for")),
        1.0..=60.0,
        retention_minutes,
        move |new_minutes| {
            let mins = new_minutes.round().max(1.0) as u64;
            Message::VisualConfigChanged {
                config: VisualConfig::Ladder(ladder::Config {
                    trade_retention: Duration::from_secs(mins * 60),
                    ..cfg
                }),
                sync_all: false,
            }
        },
        |value| format!("≈ {} min", value.round() as u64),
        Some(1.0),
    );

    let mut content = InspectorContent::new(vec![
        InspectorSection::titled("Display Options", display_options).with_modal_container(),
        InspectorSection::titled("Liquidity", liquidity).with_modal_container(),
        InspectorSection::titled("Size filter", min_trade_slider).with_modal_container(),
        InspectorSection::titled("History", retention_slider).with_modal_container(),
    ]);
    content.set_footer(row![
        space::horizontal(),
        sync_all_button(VisualConfig::Ladder(cfg))
    ]);
    content
}
