mod source;
mod tpo;

use data::chart::Basis;
use data::chart::kline::series::KlineSeries;
use data::chart::kline::{
    FetchRange, KlineStudy, TpoAnchor, TpoBoundaryEdits, TpoProfile, TpoProfileStatus,
};
use data::chart::kline::{
    KlineData, ProfilePeriod, RecurringKlineProfileIndex, StudyDataSource, VolumeProfileSchedule,
};
use exchange::adapter::Exchange;
use exchange::unit::price::PriceStep;
use exchange::{Kline, TickerInfo, Timeframe, Trade, UnixMs};
use std::collections::{BTreeMap, BTreeSet};

use self::source::ProfileKlineSource;
use self::tpo::{TpoBarScope, TpoState};

fn profile_source_timeframe(chart_timeframe: Timeframe, exchange: Exchange) -> Timeframe {
    let preferred = if chart_timeframe <= Timeframe::H2 {
        Timeframe::M1
    } else if chart_timeframe <= Timeframe::H4 {
        Timeframe::M3
    } else if chart_timeframe <= Timeframe::H12 {
        Timeframe::M5
    } else {
        Timeframe::M15
    };
    Timeframe::KLINE
        .into_iter()
        .find(|timeframe| *timeframe >= preferred && exchange.supports_kline_timeframe(*timeframe))
        .expect("all exchanges support a coarser profile source timeframe")
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProfilePlan {
    pub(super) kline_source_timeframe: Option<Timeframe>,
    kline_volume_profiles: Vec<VolumeProfileSchedule>,
    pub(super) tpo_study: Option<KlineStudy>,
    pub(super) recurring_trade_profiles: Vec<(ProfilePeriod, PriceStep)>,
}

impl ProfilePlan {
    pub(super) fn new(
        basis: Basis,
        active_studies: impl Iterator<Item = KlineStudy> + Clone,
        data: &KlineData,
    ) -> Self {
        let time_basis = basis.is_time();

        let mut tpo_study = None;
        let mut kline_volume_profiles = Vec::new();
        let mut has_kline_source = false;
        for study in active_studies.clone() {
            if time_basis && tpo_study.is_none() && study.is_tpo_profile() {
                tpo_study = Some(study);
            }
            if time_basis && study.source() == StudyDataSource::Kline {
                has_kline_source = true;
                if let Some(schedule) = study.volume_profile_schedule() {
                    kline_volume_profiles.push(schedule);
                }
            }
        }

        ProfilePlan {
            kline_source_timeframe: has_kline_source.then(|| match basis {
                Basis::Time(timeframe) => {
                    profile_source_timeframe(timeframe, data.base_ticker().exchange())
                }
                Basis::Tick(_) | Basis::Bar(_) => Timeframe::M1,
            }),
            kline_volume_profiles,
            tpo_study,
            recurring_trade_profiles: data
                .recurring_profile_cache_requirements(active_studies, basis),
        }
    }

    pub(super) fn uses_external_kline_source(&self, basis: data::chart::Basis) -> bool {
        matches!(
            (self.kline_source_timeframe, basis),
            (Some(source), data::chart::Basis::Time(chart)) if source != chart
        )
    }

    fn fetch_windows(
        &self,
        visible_window: (UnixMs, UnixMs),
        tpo_ranges: &[(UnixMs, UnixMs)],
    ) -> Vec<(UnixMs, UnixMs)> {
        let mut windows = Vec::new();
        for schedule in &self.kline_volume_profiles {
            match schedule.period() {
                None => windows.push(visible_window),
                Some(period) => {
                    windows.extend(period.windows_overlapping(visible_window.0, visible_window.1))
                }
            }
        }
        windows.extend_from_slice(tpo_ranges);
        windows.retain(|(start, end)| start < end);
        windows.sort_unstable();

        let mut merged: Vec<(UnixMs, UnixMs)> = Vec::new();
        for (start, end) in windows {
            if let Some((_, previous_end)) = merged.last_mut()
                && start <= *previous_end
            {
                *previous_end = (*previous_end).max(end);
            } else {
                merged.push((start, end));
            }
        }
        merged
    }
}

pub(super) enum ProfileTradeUpdate<'a> {
    Live(&'a [Trade]),
    Historical {
        trades: &'a [Trade],
        batches_done: bool,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum TpoEditCommand {
    SplitAt(UnixMs),
    MergeAt(UnixMs),
    MoveBoundary { from: UnixMs, to: UnixMs },
    Reset { start: UnixMs, end: UnixMs },
}

#[derive(Default)]
pub(super) struct ProfileState {
    source: ProfileKlineSource,
    tpo: TpoState,
    recurring_source: Option<RecurringProfileSource>,
    recurring: BTreeMap<ProfilePeriod, RecurringKlineProfileIndex>,
}

#[derive(Clone, Copy, PartialEq)]
struct RecurringProfileSource {
    ticker: TickerInfo,
    basis: Basis,
    timeframe: Timeframe,
    price_step: PriceStep,
}

impl ProfileState {
    pub(super) fn configure_recurring_profiles(
        &mut self,
        plan: &ProfilePlan,
        basis: Basis,
        data: &KlineData,
    ) {
        let intervals = plan
            .kline_volume_profiles
            .iter()
            .filter_map(|schedule| schedule.period())
            .collect::<BTreeSet<_>>();
        let source = plan
            .kline_source_timeframe
            .map(|timeframe| RecurringProfileSource {
                ticker: data.base_ticker(),
                basis,
                timeframe,
                price_step: data.tick_size(),
            });
        if intervals.is_empty() || source != self.recurring_source {
            self.clear_recurring_profiles();
        }
        self.recurring_source = source.filter(|_| !intervals.is_empty());
        self.recurring
            .retain(|interval, _| intervals.contains(interval));
        let Some(source) = self.recurring_source else {
            return;
        };
        let missing = intervals
            .into_iter()
            .filter(|interval| !self.recurring.contains_key(interval))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return;
        }
        let bars = if let Some((start, end)) = self.source.retained(source.timeframe) {
            if basis == Basis::Time(source.timeframe) {
                data.base_series()
                    .map(|series| series.klines_in_range(start, end))
                    .unwrap_or_default()
            } else {
                self.source
                    .bars_ref(source.timeframe)
                    .map(|bars| bars.values().copied().collect())
                    .unwrap_or_default()
            }
        } else {
            Vec::new()
        };
        for period in missing {
            let mut index = RecurringKlineProfileIndex::new(period, source.price_step);
            index.upsert_bars(&bars);
            self.recurring.insert(period, index);
        }
    }

    pub(super) fn recurring_profiles(
        &self,
    ) -> &BTreeMap<ProfilePeriod, RecurringKlineProfileIndex> {
        &self.recurring
    }

    pub(super) fn clear_recurring_profiles(&mut self) {
        self.recurring.clear();
        self.recurring_source = None;
    }

    pub(super) fn kline_fetch_windows(
        &self,
        plan: &ProfilePlan,
        visible_window: Option<(UnixMs, UnixMs)>,
        now: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        let anchor = plan
            .tpo_study
            .filter(|study| study.source() == StudyDataSource::Kline)
            .and_then(|study| study.tpo_anchor())
            .unwrap_or_default();
        let fallback_start = anchor.floor(now);
        let visible_window =
            visible_window.unwrap_or_else(|| (fallback_start, anchor.offset(fallback_start, 1)));
        let tpo_ranges = if plan
            .tpo_study
            .is_some_and(|study| study.source() == StudyDataSource::Kline)
        {
            self.profile_ranges_overlapping(visible_window.0, visible_window.1, anchor)
        } else {
            Vec::new()
        };
        plan.fetch_windows(visible_window, &tpo_ranges)
    }

    pub(super) fn insert_profile_kline_bars(&mut self, timeframe: Timeframe, bars: &[Kline]) {
        let changed = self.source.insert_bars(timeframe, bars);
        if !self.recurring.is_empty()
            && let Some(source) = self.source.bars_ref(timeframe)
        {
            let bars = changed
                .iter()
                .filter_map(|time| source.get(time).copied())
                .collect::<Vec<_>>();
            for index in self.recurring.values_mut() {
                index.upsert_bars(&bars);
            }
        }
        self.tpo.mark_kline_bars_dirty(timeframe, &changed);
    }

    pub(super) fn insert_profile_empty_range(
        &mut self,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> bool {
        self.source.insert_empty_range(timeframe, from, to)
    }

    pub(super) fn apply_chart_kline_bars(&mut self, timeframe: Timeframe, bars: &[Kline]) {
        let changed = bars
            .iter()
            .map(|bar| bar.time)
            .filter(|time| self.source.is_active(timeframe, *time))
            .collect::<Vec<_>>();
        if !self.recurring.is_empty() {
            let bars = bars
                .iter()
                .filter(|bar| self.source.is_active(timeframe, bar.time))
                .copied()
                .collect::<Vec<_>>();
            for index in self.recurring.values_mut() {
                index.upsert_bars(&bars);
            }
        }
        self.tpo.mark_kline_bars_dirty(timeframe, &changed);
    }

    pub(super) fn apply_edit(&mut self, edit: TpoEditCommand, anchor: TpoAnchor) {
        self.tpo.apply_edit(edit, anchor);
    }

    pub(super) fn profile_source_map(
        &self,
        timeframe: Timeframe,
    ) -> Option<&BTreeMap<UnixMs, Kline>> {
        self.source.bars_ref(timeframe)
    }

    pub(super) fn profile_source_range(&self, timeframe: Timeframe) -> Option<(UnixMs, UnixMs)> {
        self.source.retained(timeframe)
    }

    pub(super) fn source_revision(&self) -> u64 {
        self.source.revision()
    }

    pub(super) fn configure_source_retention(
        &mut self,
        windows: &[(UnixMs, UnixMs)],
        visible_span: u64,
        now: UnixMs,
        timeframe: Timeframe,
        invalidate_tpo: bool,
        chart_source: Option<&KlineSeries>,
    ) -> bool {
        let fallback_start = now.floor_to(Timeframe::D1);
        let windows = if windows.is_empty() {
            vec![(
                fallback_start,
                fallback_start.offset_by_timeframe(Timeframe::D1, 1),
            )]
        } else {
            windows.to_vec()
        };
        let previous = self.source.retained(timeframe);
        let changed = self
            .source
            .configure_retention(&windows, visible_span, timeframe);
        if changed && let Some((start, end)) = self.source.retained(timeframe) {
            for index in self.recurring.values_mut() {
                index.retain_range(start, end);
            }
            if !self.recurring.is_empty()
                && let Some(series) = chart_source
            {
                let bars = match previous {
                    Some((previous_start, previous_end)) => {
                        let mut bars = series.klines_in_range(start, end.min(previous_start));
                        bars.extend(series.klines_in_range(start.max(previous_end), end));
                        bars
                    }
                    None => series.klines_in_range(start, end),
                };
                for index in self.recurring.values_mut() {
                    index.upsert_bars(&bars);
                }
            }
        }
        if changed && invalidate_tpo {
            self.tpo.invalidate();
        }
        changed
    }

    pub(super) fn profile_fetch_ranges(
        &mut self,
        windows: &[(UnixMs, UnixMs)],
        now: UnixMs,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
    ) -> Vec<(FetchRange, Vec<TickerInfo>)> {
        self.source
            .fetch_ranges(windows, now, ticker_info, timeframe)
    }

    pub(super) fn clear_kline_source(&mut self) {
        self.source.clear();
        self.clear_recurring_profiles();
    }

    pub(super) fn rebuild_tpo_from_klines(
        &mut self,
        study: Option<KlineStudy>,
        chart_source: Option<&data::chart::kline::series::KlineSeries>,
        price_step: PriceStep,
        source_timeframe: Timeframe,
        now: UnixMs,
    ) -> bool {
        let source = &self.source;
        self.tpo.rebuild(
            study,
            |scope| {
                let Some((retained_start, retained_end)) = source.retained(source_timeframe) else {
                    return Vec::new();
                };
                let (start, end) = match scope {
                    TpoBarScope::Retained => (retained_start, retained_end),
                    TpoBarScope::Session { start, end } => {
                        (start.max(retained_start), end.min(retained_end))
                    }
                };
                if start >= end {
                    return Vec::new();
                }
                if let Some(series) = chart_source {
                    series.klines_in_range(start, end)
                } else {
                    source
                        .bars_ref(source_timeframe)
                        .map(|bars| bars.range(start..end).map(|(_, bar)| *bar).collect())
                        .unwrap_or_default()
                }
            },
            price_step,
            source_timeframe,
            now,
        )
    }

    pub(super) fn rebuild_tpo_from_trades(
        &mut self,
        study: Option<KlineStudy>,
        trades: &[Trade],
        trade_base: usize,
        trade_sequence_id: Option<uuid::Uuid>,
        price_step: PriceStep,
        now: UnixMs,
        coverage: impl Fn(UnixMs, UnixMs) -> TpoProfileStatus,
    ) -> bool {
        self.tpo.rebuild_trades(
            study,
            trades,
            trade_base,
            trade_sequence_id,
            price_step,
            now,
            coverage,
        )
    }

    pub(super) fn clear_tpo_source(&mut self) -> bool {
        self.tpo.clear_source()
    }

    pub(super) fn apply_trade_update(&mut self, update: ProfileTradeUpdate<'_>) {
        self.tpo.apply_trade_update(update);
    }

    pub(super) fn invalidate_tpo(&mut self) {
        self.tpo.invalidate();
    }

    pub(super) fn profiles(&self) -> &[TpoProfile] {
        self.tpo.profiles()
    }

    pub(super) fn edits(&self) -> &TpoBoundaryEdits {
        self.tpo.edits()
    }

    pub(super) fn profile_ranges_overlapping(
        &self,
        start: UnixMs,
        end: UnixMs,
        anchor: TpoAnchor,
    ) -> Vec<(UnixMs, UnixMs)> {
        self.tpo.profile_ranges_overlapping(start, end, anchor)
    }

    pub(super) fn restore_edits(&mut self, edits: TpoBoundaryEdits) {
        self.tpo.restore_edits(edits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::chart::Basis;
    use data::chart::kline::ProfilePeriod;
    use data::session::SessionKind;
    use exchange::{TickMultiplier, Ticker, TickerInfo, adapter::Exchange};

    fn ticker_info() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        )
    }

    fn plan(schedules: Vec<VolumeProfileSchedule>) -> ProfilePlan {
        ProfilePlan {
            kline_source_timeframe: Some(Timeframe::M1),
            kline_volume_profiles: schedules,
            tpo_study: None,
            recurring_trade_profiles: Vec::new(),
        }
    }

    /// UTC time on a January 2024 day (19 is a Friday, 22 a Monday).
    fn jan_2024(day: u64, hour: u64, minute: u64) -> UnixMs {
        let jan_1_2024 = 19_723 * 86_400_000;
        UnixMs::new(jan_1_2024 + (day - 1) * 86_400_000 + hour * 3_600_000 + minute * 60_000)
    }

    #[test]
    fn session_fetch_windows_for_friday_to_monday_are_two_sessions() {
        let plan = plan(vec![VolumeProfileSchedule::Session(
            SessionKind::NewYorkCash,
        )]);
        let windows = plan.fetch_windows((jan_2024(19, 0, 0), jan_2024(22, 23, 0)), &[]);
        assert_eq!(
            windows,
            vec![
                (jan_2024(19, 14, 30), jan_2024(19, 21, 0)),
                (jan_2024(22, 14, 30), jan_2024(22, 21, 0)),
            ]
        );
    }

    #[test]
    fn daily_fetch_windows_still_follow_the_interval_grid() {
        let plan = plan(vec![VolumeProfileSchedule::Recurring {
            interval: Timeframe::D1,
        }]);
        let windows = plan.fetch_windows((jan_2024(19, 5, 0), jan_2024(21, 5, 0)), &[]);
        // Three daily windows that touch each other are merged into one fetch.
        assert_eq!(windows, vec![(jan_2024(19, 0, 0), jan_2024(22, 0, 0))]);
    }

    #[test]
    fn switching_daily_to_session_drops_the_daily_index() {
        let info = ticker_info();
        let basis = Basis::Time(Timeframe::M5);
        let data = KlineData::new(info, TickMultiplier(1));
        let mut state = ProfileState::default();

        let daily = plan(vec![VolumeProfileSchedule::Recurring {
            interval: Timeframe::D1,
        }]);
        state.configure_recurring_profiles(&daily, basis, &data);
        assert_eq!(
            state
                .recurring_profiles()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![ProfilePeriod::Fixed(Timeframe::D1)]
        );

        let session = plan(vec![VolumeProfileSchedule::Session(
            SessionKind::NewYorkCash,
        )]);
        state.configure_recurring_profiles(&session, basis, &data);
        assert_eq!(
            state
                .recurring_profiles()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![ProfilePeriod::Session(SessionKind::NewYorkCash)]
        );
    }
}
