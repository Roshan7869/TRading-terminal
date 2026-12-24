//! Drawer views. Everything shown here is precomputed by the tick or by an
//! update, so drawing never walks the ticker universe.

use super::{Currency, MarketIntel, Message, VENUES};
use crate::screen::dashboard::DrawerKind;
use crate::style::{self, text_size};

use data::UserTimezone;
use data::alerts::{AlertMetric, AlertOp, MetricAlertEntry, MetricAlertRule, RuleStatus};
use data::config::timezone::TimeLabelKind;
use data::market_scan::{ScanMetric, ScanRow};
use data::options::DEALER_ASSUMPTION;
use exchange::adapter::Venue;
use exchange::{Ticker, Timeframe, UnixMs};

use iced::widget::{
    button, column, container, pick_list, row, scrollable, space, text, text_input,
};
use iced::{Alignment, Element, Length};

const DRAWER_HEIGHT: f32 = 260.0;
const STRIKES_SHOWN: usize = 25;

/// Body of one of the three market intelligence drawers.
pub fn drawer<'a>(
    intel: &'a MarketIntel,
    kind: DrawerKind,
    focused: Option<Ticker>,
) -> Element<'a, Message> {
    let body = match kind {
        DrawerKind::MarketScan => intel.scan_view(),
        DrawerKind::Options => intel.options_view(),
        _ => intel.alerts_view(focused),
    };
    container(body)
        .height(DRAWER_HEIGHT)
        .width(Length::Fill)
        .into()
}

fn small<'a>(value: impl text::IntoFragment<'a>) -> iced::widget::Text<'a> {
    text(value).size(text_size::SMALL)
}

fn cell<'a>(value: impl text::IntoFragment<'a>, portion: u16) -> Element<'a, Message> {
    small(value).width(Length::FillPortion(portion)).into()
}

fn chip<'a>(
    label: impl text::IntoFragment<'a>,
    selected: bool,
) -> iced::widget::Button<'a, Message> {
    button(small(label))
        .padding([2, 6])
        .style(move |theme, status| style::button::menu_body(theme, status, selected))
}

fn scroll<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    scrollable(content)
        .height(Length::Fill)
        .style(style::scroll_bar)
        .into()
}

fn age_text(now: u64, then: u64) -> String {
    let seconds = now.saturating_sub(then) / 1_000;
    if seconds < 120 {
        format!("{seconds}s ago")
    } else {
        format!("{}m ago", seconds / 60)
    }
}

/// Truthful one-line state of a polled source.
fn source_text(name: &str, schedule: Option<&super::Schedule>, now: u64) -> String {
    match schedule {
        Some(schedule) => match (&schedule.last_error, schedule.last_success) {
            (Some(error), Some(at)) => {
                format!("{name}: failed: {error} (data from {})", age_text(now, at))
            }
            (Some(error), None) => format!("{name}: failed: {error}"),
            (None, Some(at)) => format!("{name}: updated {}", age_text(now, at)),
            (None, None) => format!("{name}: waiting for first update"),
        },
        None => format!("{name}: waiting for first update"),
    }
}

fn percent(value: Option<f64>, decimals: usize) -> String {
    value.map_or_else(
        || "n/a".to_owned(),
        |v| format!("{:+.decimals$}%", v * 100.0),
    )
}

fn number(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), price_text)
}

fn price_text(value: f64) -> String {
    let decimals = match value.abs() {
        v if v >= 1_000.0 => 1,
        v if v >= 1.0 => 3,
        _ => 6,
    };
    format!("{value:.decimals$}")
}

fn usd(value: f64) -> String {
    ScanMetric::Turnover24h.format(value)
}

fn local_time(time: UnixMs) -> String {
    UserTimezone::Local
        .format_with_kind(
            time.as_u64() as i64,
            TimeLabelKind::Custom("%d %b %H:%M:%S"),
        )
        .unwrap_or_else(|| "n/a".to_owned())
}

fn date_text(time: UnixMs) -> String {
    UserTimezone::Utc
        .format_with_kind(time.as_u64() as i64, TimeLabelKind::Custom("%d %b %y"))
        .unwrap_or_else(|| "n/a".to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MetricChoice(ScanMetric);

impl std::fmt::Display for MetricChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AlertMetricChoice(AlertMetric);

impl std::fmt::Display for AlertMetricChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.unit_hint() {
            "" => f.write_str(self.0.label()),
            unit => write!(f, "{} ({unit})", self.0.label()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct OpChoice(AlertOp);

impl std::fmt::Display for OpChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            AlertOp::Above => "above",
            AlertOp::Below => "below",
            AlertOp::CrossesAbove => "crosses above",
            AlertOp::CrossesBelow => "crosses below",
        })
    }
}

const OPS: [OpChoice; 4] = [
    OpChoice(AlertOp::Above),
    OpChoice(AlertOp::Below),
    OpChoice(AlertOp::CrossesAbove),
    OpChoice(AlertOp::CrossesBelow),
];

#[derive(Debug, Clone, Copy, PartialEq)]
struct ExpiryChoice(Option<UnixMs>);

impl std::fmt::Display for ExpiryChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(expiry) => f.write_str(&date_text(expiry)),
            None => f.write_str("All expiries"),
        }
    }
}

pub(super) fn status_text(rule: &MetricAlertRule, status: Option<RuleStatus>) -> String {
    let waiting = |metric: AlertMetric, verb: &str| match (metric, rule.timeframe) {
        // A market that is not polled gets its price only from an open chart.
        (AlertMetric::Price, _) if !super::polled_for_snapshots(rule.ticker.exchange) => {
            format!("{verb} {} (needs an open chart)", metric.label())
        }
        (_, Some(timeframe)) if metric.is_bar_metric() => format!(
            "{verb} {} (needs an open {timeframe} chart)",
            metric.label()
        ),
        _ => format!("{verb} {}", metric.label()),
    };
    match status {
        Some(RuleStatus::Disabled) => "Disabled".to_owned(),
        Some(RuleStatus::Muted) => "Muted".to_owned(),
        Some(RuleStatus::WaitingForData(metric)) => waiting(metric, "Waiting for"),
        Some(RuleStatus::Stale(metric)) => waiting(metric, "Stale"),
        Some(RuleStatus::Armed) => "Armed".to_owned(),
        Some(RuleStatus::Triggered) => "Triggered".to_owned(),
        Some(RuleStatus::CoolingDown) => "Cooling down".to_owned(),
        None => "n/a".to_owned(),
    }
}

impl MarketIntel {
    fn demo_notice<'a>(&self) -> Option<Element<'a, Message>> {
        self.demo
            .then(|| small("Demo workspace is offline: market data is not fetched here.").into())
    }

    fn scan_view(&self) -> Element<'_, Message> {
        let now = self.now.as_u64();

        let mut controls = row![
            pick_list(
                ScanMetric::ALL.map(MetricChoice),
                Some(MetricChoice(self.metric)),
                |choice| Message::SetScanMetric(choice.0),
            )
            .text_size(text_size::SMALL),
            small("Min 24h turnover (USD)"),
            text_input("0", &self.min_turnover_input)
                .on_input(Message::SetMinTurnover)
                .size(text_size::SMALL)
                .width(110),
        ]
        .align_y(Alignment::Center)
        .spacing(8);
        for venue in VENUES {
            controls = controls.push(
                chip(venue.to_string(), self.enabled_venues.contains(&venue))
                    .on_press(Message::ToggleVenue(venue)),
            );
        }

        let mut body = column![controls].spacing(4);
        if let Some(notice) = self.demo_notice() {
            body = body.push(notice);
        }

        let status = self
            .enabled_venues
            .iter()
            .map(|venue| source_text(&venue.to_string(), self.venues.get(venue), now))
            .collect::<Vec<_>>()
            .join("  |  ");
        body = body.push(small(status));

        if self.liquidations_wanted {
            let note = "Liquidations: Binance only, at most one per symbol per second, \
                        so totals are a lower bound";
            body = body.push(match &self.liquidations_error {
                Some(error) => small(format!("{note}. Feed disconnected: {error}")),
                None => small(note),
            });
        }

        let Some(report) = self.report.as_ref() else {
            let empty = if self.enabled_venues.is_empty() {
                "Select at least one venue"
            } else {
                "Waiting for first update"
            };
            return body.push(small(empty)).into();
        };

        body = body.push(small(format!(
            "{} rows. Excluded: {} stale, {} below turnover. Missing {}: {}",
            report.rows.len(),
            report.excluded_stale,
            report.excluded_turnover,
            report.metric.label(),
            report.missing_metric,
        )));

        let header = row![
            cell("#", 2),
            cell("Symbol", 9),
            cell("Venue", 6),
            cell("Mark", 6),
            cell(report.metric.label(), 8),
            cell("Pctile", 4),
            cell("Fund 8h", 5),
            cell("OI 1h", 5),
            cell("Premium", 5),
            cell("Rel vol", 4),
            cell("Spread", 5),
            cell("Turnover", 5),
            space::horizontal().width(44),
        ]
        .spacing(4)
        .padding([0, 6]);

        let mut rows = column![].spacing(1);
        for (index, scan_row) in report.rows.iter().enumerate() {
            rows = rows.push(scan_line(index + 1, report.metric, scan_row));
        }

        body.push(header).push(scroll(rows)).into()
    }

    fn alerts_view(&self, focused: Option<Ticker>) -> Element<'_, Message> {
        let now = self.now;
        let form = &self.form;

        let ticker_text = form.ticker.map_or_else(
            || "No ticker chosen".to_owned(),
            |t| format!("{} ({})", t.display_as_str(), t.exchange),
        );
        let head = row![
            small(ticker_text),
            chip("Use focused pane", false).on_press_maybe(focused.map(Message::SetFormTicker)),
            small("Timeframe"),
            pick_list(
                Timeframe::KLINE,
                Some(form.timeframe),
                Message::SetFormTimeframe
            )
            .text_size(text_size::SMALL),
        ]
        .align_y(Alignment::Center)
        .spacing(6);
        let mut editor = column![head].spacing(4);
        for (index, condition) in form.conditions.iter().enumerate() {
            editor = editor.push(
                row![
                    pick_list(
                        AlertMetric::ALL.map(AlertMetricChoice),
                        Some(AlertMetricChoice(condition.metric)),
                        move |choice| Message::SetFormMetric(index, choice.0),
                    )
                    .text_size(text_size::SMALL),
                    pick_list(OPS, Some(OpChoice(condition.op)), move |choice| {
                        Message::SetFormOp(index, choice.0)
                    })
                    .text_size(text_size::SMALL),
                    text_input("threshold", &condition.threshold)
                        .on_input(move |value| Message::SetFormThreshold(index, value))
                        .on_submit(Message::AddRule)
                        .size(text_size::SMALL)
                        .width(90),
                    chip("Remove", false).on_press_maybe(
                        (form.conditions.len() > 1).then_some(Message::RemoveCondition(index))
                    ),
                ]
                .align_y(Alignment::Center)
                .spacing(6),
            );
        }
        editor = editor.push(
            row![
                chip("Add condition", false).on_press_maybe(
                    (form.conditions.len() < data::alerts::MAX_METRIC_ALERT_CONDITIONS)
                        .then_some(Message::AddCondition)
                ),
                small("Cooldown (min)"),
                text_input("5", &form.cooldown_minutes)
                    .on_input(Message::SetFormCooldown)
                    .size(text_size::SMALL)
                    .width(50),
                chip("Add rule", true).on_press(Message::AddRule),
            ]
            .align_y(Alignment::Center)
            .spacing(6),
        );
        if let Some(error) = &form.error {
            editor = editor.push(small(error.as_str()).style(iced::widget::text::danger));
        }
        editor = editor
            .push(small(
                "Bar metrics (volume, delta, absorption) work only while a chart with this \
                 ticker and timeframe is open. Buy absorption means buying absorbed at a \
                 bar high (1 = yes).",
            ))
            .push(small(
                "Order-block zone alerts are separate: see the Scanner pane.",
            ));

        let mut rules = column![].spacing(2);
        if let Some(notice) = self.demo_notice() {
            rules = rules.push(notice);
        }
        if let Some(error) = self.load_error() {
            rules = rules.push(small(error).style(iced::widget::text::danger));
        }
        if let Some(error) = &self.store.save_error {
            rules = rules.push(small(format!("Saving alerts failed: {error}")));
        }
        for venue in VENUES {
            if self.rules_need_venue(venue) {
                rules = rules.push(small(source_text(
                    &venue.to_string(),
                    self.venues.get(&venue),
                    now.as_u64(),
                )));
            }
        }
        if self.alerts.rules().is_empty() {
            rules = rules.push(small("No rules yet. Nothing is being monitored."));
        }
        for rule in self.alerts.rules() {
            rules = rules.push(self.rule_line(rule));
        }

        let mut history = column![
            row![
                small("History (newest first)"),
                space::horizontal(),
                chip("Clear", false).on_press_maybe(
                    (!self.alerts.history().is_empty()).then_some(Message::ClearHistory)
                ),
            ]
            .align_y(Alignment::Center)
        ]
        .spacing(2);
        if self.alerts.history().is_empty() {
            history = history.push(small("No alerts have fired."));
        }
        for entry in self.alerts.history() {
            history = history.push(history_line(entry));
        }

        row![
            container(scroll(editor)).width(Length::FillPortion(5)),
            container(scroll(rules)).width(Length::FillPortion(4)),
            container(scroll(history)).width(Length::FillPortion(4)),
        ]
        .spacing(10)
        .into()
    }

    fn rule_line<'a>(&self, rule: &'a MetricAlertRule) -> Element<'a, Message> {
        let conditions = rule
            .conditions
            .iter()
            .map(|c| {
                format!(
                    "{} {} {}{}",
                    c.metric.label(),
                    OpChoice(c.op),
                    c.threshold,
                    c.metric.unit_hint()
                )
            })
            .collect::<Vec<_>>()
            .join(" and ");
        let timeframe = rule
            .timeframe
            .map_or_else(String::new, |tf| format!(" {tf}"));
        let id = rule.id;

        column![
            small(format!(
                "{}{timeframe}: {conditions}",
                rule.ticker.display_as_str()
            )),
            small(status_text(rule, self.alerts.status(id, self.now))),
            row![
                space::horizontal(),
                chip(if rule.muted { "Unmute" } else { "Mute" }, rule.muted)
                    .on_press(Message::SetMuted(id, !rule.muted)),
                chip(if rule.enabled { "Disable" } else { "Enable" }, false)
                    .on_press(Message::SetEnabled(id, !rule.enabled)),
                chip("Delete", false).on_press(Message::DeleteRule(id)),
            ]
            .align_y(Alignment::Center)
            .spacing(4),
        ]
        .spacing(1)
        .into()
    }

    fn options_view(&self) -> Element<'_, Message> {
        let now = self.now.as_u64();
        let options = &self.options;

        let mut controls = row![].align_y(Alignment::Center).spacing(8);
        for currency in Currency::ALL {
            controls = controls.push(
                chip(currency.code(), options.currency == currency)
                    .on_press(Message::SetCurrency(currency)),
            );
        }
        let choices: Vec<ExpiryChoice> = std::iter::once(ExpiryChoice(None))
            .chain(options.expiries.iter().map(|e| ExpiryChoice(Some(*e))))
            .collect();
        controls = controls
            .push(
                pick_list(choices, Some(ExpiryChoice(options.expiry)), |choice| {
                    Message::SetExpiry(choice.0)
                })
                .text_size(text_size::SMALL),
            )
            .push(small(source_text(
                "Deribit",
                options.schedules.get(&options.currency),
                now,
            )));

        let mut body = column![controls].spacing(4);
        if let Some(notice) = self.demo_notice() {
            body = body.push(notice);
        }

        let (Some(report), Some((spot, spot_source))) = (&options.gamma, &options.spot) else {
            let empty = if options.quotes.contains_key(&options.currency) {
                "No usable quotes or spot price for this selection"
            } else {
                "Waiting for first update"
            };
            return body.push(small(empty)).into();
        };

        // With "All expiries", the nearest expiry stands for max pain and ATM IV.
        let shown = match options.expiry {
            Some(expiry) => options.summaries.iter().find(|s| s.expiry == expiry),
            None => options.summaries.first(),
        };
        let shown_label = match options.expiry {
            Some(_) => String::new(),
            None => shown.map_or_else(String::new, |s| format!(" ({})", date_text(s.expiry))),
        };
        let (call_oi, put_oi) = options
            .summaries
            .iter()
            .filter(|s| options.expiry.is_none_or(|e| s.expiry == e))
            .fold((0.0, 0.0), |acc, s| (acc.0 + s.call_oi, acc.1 + s.put_oi));
        let ratio = (call_oi > 0.0).then(|| put_oi / call_oi);
        let max_pain = shown.and_then(|s| s.max_pain);

        body = body.push(small(format!(
            "Spot {} ({spot_source})  |  Total GEX {}  |  Gamma flip {}  |  Call wall {}  |  \
             Put wall {}  |  Put/call OI {}  |  Max pain{shown_label} {}  |  ATM IV{shown_label} {}",
            price_text(*spot),
            usd(report.total_gex_usd),
            number(report.gamma_flip),
            number(report.call_wall),
            number(report.put_wall),
            ratio.map_or_else(|| "n/a".to_owned(), |r| format!("{r:.2}")),
            number(max_pain),
            shown.and_then(|s| s.atm_iv).map_or_else(
                || "n/a".to_owned(),
                |iv| format!("{:.1}%", iv * 100.0)
            ),
        )));
        body = body.push(small(format!(
            "{DEALER_ASSUMPTION} Quotes without IV: {}.",
            report.quotes_without_iv
        )));

        // The strikes nearest spot, highest first.
        let mut nearest: Vec<_> = report.strikes.iter().collect();
        nearest.sort_by(|a, b| (a.strike - spot).abs().total_cmp(&(b.strike - spot).abs()));
        nearest.truncate(STRIKES_SHOWN);
        nearest.sort_by(|a, b| b.strike.total_cmp(&a.strike));
        let largest = nearest
            .iter()
            .map(|s| s.net_gex_usd.abs())
            .fold(0.0_f64, f64::max);

        let mut bars =
            column![small("Net GEX per strike (left negative, right positive)")].spacing(1);
        for strike in nearest {
            bars = bars.push(gex_bar(strike.strike, strike.net_gex_usd, largest));
        }

        let mut table = column![
            row![
                cell("Expiry", 4),
                cell("Call OI", 3),
                cell("Put OI", 3),
                cell("P/C", 2),
                cell("ATM IV", 3),
                cell("Max pain", 3),
                cell("Net GEX", 3),
            ]
            .spacing(4)
        ]
        .spacing(1);
        for summary in &options.summaries {
            table = table.push(
                row![
                    cell(date_text(summary.expiry), 4),
                    cell(format!("{:.0}", summary.call_oi), 3),
                    cell(format!("{:.0}", summary.put_oi), 3),
                    cell(
                        summary
                            .put_call_ratio
                            .map_or_else(|| "n/a".to_owned(), |r| format!("{r:.2}")),
                        2
                    ),
                    cell(
                        summary
                            .atm_iv
                            .map_or_else(|| "n/a".to_owned(), |iv| format!("{:.1}%", iv * 100.0)),
                        3
                    ),
                    cell(number(summary.max_pain), 3),
                    cell(summary.net_gex_usd.map_or_else(|| "n/a".to_owned(), usd), 3),
                ]
                .spacing(4),
            );
        }

        body.push(
            row![
                container(scroll(bars)).width(Length::FillPortion(5)),
                container(scroll(table)).width(Length::FillPortion(6)),
            ]
            .spacing(12),
        )
        .into()
    }
}

fn scan_line<'a>(rank: usize, metric: ScanMetric, row_data: &ScanRow) -> Element<'a, Message> {
    let value = |m: ScanMetric| {
        row_data
            .value(m)
            .map_or_else(|| "n/a".to_owned(), |v| m.format(v))
    };
    let ticker = row_data.ticker;
    let venue: Venue = ticker.exchange.venue();
    let line = row![
        cell(rank.to_string(), 2),
        cell(ticker.display_as_str().to_owned(), 9),
        cell(venue.to_string(), 6),
        cell(number(row_data.mark_price), 6),
        cell(value(metric), 8),
        cell(
            row_data
                .percentile
                .map_or_else(|| "n/a".to_owned(), |p| format!("{:.0}", p * 100.0)),
            4
        ),
        cell(percent(row_data.value(ScanMetric::FundingRate8h), 4), 5),
        cell(value(ScanMetric::OpenInterestChange1h), 5),
        cell(value(ScanMetric::Premium), 5),
        cell(value(ScanMetric::RelativeVolume), 4),
        cell(value(ScanMetric::SpreadBps), 5),
        cell(value(ScanMetric::Turnover24h), 5),
    ]
    .spacing(4);

    row![
        button(line)
            .padding([1, 6])
            .width(Length::Fill)
            .style(|theme, status| style::button::menu_body(theme, status, false))
            .on_press(Message::OpenTicker(ticker)),
        chip("Alert", false)
            .width(44)
            .on_press(Message::AlertFromRow(ticker)),
    ]
    .spacing(4)
    .into()
}

fn history_line<'a>(entry: &'a MetricAlertEntry) -> Element<'a, Message> {
    let muted = if entry.muted { " (muted)" } else { "" };
    button(small(format!(
        "{}  {}{muted}",
        local_time(entry.recorded_at),
        entry.summary
    )))
    .padding([1, 4])
    .width(Length::Fill)
    .style(|theme, status| style::button::menu_body(theme, status, false))
    .on_press(Message::OpenTicker(entry.ticker))
    .into()
}

fn gex_bar<'a>(strike: f64, value: f64, largest: f64) -> Element<'a, Message> {
    let share = if largest > 0.0 {
        (value.abs() / largest * 100.0).round().clamp(0.0, 100.0) as u16
    } else {
        0
    };
    let half = |filled: u16, positive: bool| {
        let bar = container(space::horizontal())
            .height(8)
            .width(Length::FillPortion(filled.max(1)))
            .style(move |theme: &iced::Theme| {
                let palette = theme.extended_palette();
                let color = if positive {
                    palette.success.base.color
                } else {
                    palette.danger.base.color
                };
                container::Style {
                    background: (filled > 0).then(|| color.into()),
                    ..Default::default()
                }
            });
        let gap = space::horizontal().width(Length::FillPortion((100 - filled).max(1)));
        let line = if positive {
            row![bar, gap]
        } else {
            row![gap, bar]
        };
        line.width(Length::FillPortion(1))
    };

    row![
        small(format!("{strike:.0}")).width(56),
        half(if value < 0.0 { share } else { 0 }, false),
        half(if value > 0.0 { share } else { 0 }, true),
        small(usd(value)).width(72),
    ]
    .align_y(Alignment::Center)
    .spacing(2)
    .into()
}
