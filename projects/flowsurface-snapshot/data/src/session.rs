//! New York cash session windows in UTC.
//!
//! Uses US daylight saving rules only. US exchange holidays are not removed,
//! so a holiday still gets a window.

use exchange::UnixMs;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

const MS_PER_MINUTE: i64 = 60_000;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;
const MS_PER_WEEK: i64 = 7 * MS_PER_DAY;
const NY_OPEN_MIN_OF_DAY: i64 = 9 * 60 + 30;
const NY_CLOSE_MIN_OF_DAY: i64 = 16 * 60;
/// Most days one `windows_overlapping` call scans. Keeps huge ranges cheap.
const MAX_SCAN_DAYS: i64 = 3_660;
/// Most weeks one `windows_overlapping` call returns for `SessionKind::Week`.
const MAX_SCAN_WEEKS: i64 = MAX_SCAN_DAYS / 7 + 1;

/// A market session that has a fixed local time window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SessionKind {
    NewYorkCash,
    /// Monday 00:00 UTC to the next Monday 00:00 UTC.
    Week,
}

impl Display for SessionKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewYorkCash => formatter.write_str("New York session"),
            Self::Week => formatter.write_str("Week"),
        }
    }
}

/// One session in UTC. `start` is before `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionWindow {
    pub start: UnixMs,
    pub end: UnixMs,
}

/// UTC offset in hours of New York at this instant: -4 (EDT) or -5 (EST).
pub fn new_york_offset_hours(utc: UnixMs) -> i64 {
    offset_hours_at_ms(to_i64(utc))
}

/// The session that contains this instant, or `None` outside the session.
pub fn session_containing(kind: SessionKind, utc: UnixMs) -> Option<SessionWindow> {
    match kind {
        SessionKind::NewYorkCash => {
            let instant = to_i64(utc);
            let local_day = local_day_index(instant);
            let (start, end) = new_york_cash_window_on_day(local_day)?;
            if start <= instant && instant < end {
                window(start, end)
            } else {
                None
            }
        }
        SessionKind::Week => {
            let (start, end) = week_window_on_day(to_i64(utc).div_euclid(MS_PER_DAY));
            window(start, end)
        }
    }
}

/// The first session that starts after `start`. Weekends are at most two
/// days long, so a ten-day search always finds it.
pub fn session_after(kind: SessionKind, start: UnixMs) -> Option<SessionWindow> {
    match kind {
        SessionKind::NewYorkCash => {
            let from_ms = to_i64(start);
            let first_day = local_day_index(from_ms).saturating_sub(1);
            (first_day..=first_day.saturating_add(10))
                .filter_map(new_york_cash_window_on_day)
                .find(|&(window_start, _)| window_start > from_ms)
                .and_then(|(window_start, window_end)| window(window_start, window_end))
        }
        SessionKind::Week => {
            let (week_start, _) = week_window_on_day(to_i64(start).div_euclid(MS_PER_DAY));
            window(
                week_start.saturating_add(MS_PER_WEEK),
                week_start.saturating_add(2 * MS_PER_WEEK),
            )
        }
    }
}

/// All sessions that overlap the half-open range `[start, end)`.
///
/// Sessions are found by New York date, so the result is in time order. At
/// most `MAX_SCAN_DAYS` days are scanned, so a very long range returns only
/// the sessions in its first part.
pub fn windows_overlapping(kind: SessionKind, start: UnixMs, end: UnixMs) -> Vec<SessionWindow> {
    if start >= end {
        return Vec::new();
    }
    match kind {
        SessionKind::NewYorkCash => {
            let from_ms = to_i64(start);
            let to_ms = to_i64(end);
            let first_day = local_day_index(from_ms).saturating_sub(1);
            let last_day = local_day_index(to_ms)
                .saturating_add(1)
                .min(first_day.saturating_add(MAX_SCAN_DAYS));
            (first_day..=last_day)
                .filter_map(new_york_cash_window_on_day)
                .filter(|&(window_start, window_end)| window_start < to_ms && window_end > from_ms)
                .filter_map(|(window_start, window_end)| window(window_start, window_end))
                .collect()
        }
        SessionKind::Week => {
            let from_ms = to_i64(start);
            let to_ms = to_i64(end);
            let (first_week, _) = week_window_on_day(from_ms.div_euclid(MS_PER_DAY));
            (0..MAX_SCAN_WEEKS)
                .map(|week| first_week.saturating_add(week.saturating_mul(MS_PER_WEEK)))
                .take_while(|&week_start| week_start < to_ms)
                .filter_map(|week_start| window(week_start, week_start.saturating_add(MS_PER_WEEK)))
                .collect()
        }
    }
}

fn window(start_ms: i64, end_ms: i64) -> Option<SessionWindow> {
    Some(SessionWindow {
        start: from_i64(start_ms)?,
        end: from_i64(end_ms)?,
    })
}

fn to_i64(time: UnixMs) -> i64 {
    i64::try_from(time.as_u64()).unwrap_or(i64::MAX)
}

fn from_i64(ms: i64) -> Option<UnixMs> {
    u64::try_from(ms).ok().map(UnixMs::new)
}

/// Days since 1970-01-01 of the New York date that a UTC instant falls on.
fn local_day_index(instant_ms: i64) -> i64 {
    let offset = offset_hours_at_ms(instant_ms);
    instant_ms
        .saturating_add(offset.saturating_mul(MS_PER_HOUR))
        .div_euclid(MS_PER_DAY)
}

/// Offset in hours for a UTC instant in milliseconds. Clock changes happen at
/// 07:00 UTC (second Sunday of March) and 06:00 UTC (first Sunday of November).
fn offset_hours_at_ms(instant_ms: i64) -> i64 {
    let year = civil_from_days(instant_ms.div_euclid(MS_PER_DAY)).0;
    let dst_start = second_sunday_of_march(year)
        .saturating_mul(MS_PER_DAY)
        .saturating_add(7 * MS_PER_HOUR);
    let dst_end = first_sunday_of_november(year)
        .saturating_mul(MS_PER_DAY)
        .saturating_add(6 * MS_PER_HOUR);
    if dst_start <= instant_ms && instant_ms < dst_end {
        -4
    } else {
        -5
    }
}

/// UTC start and end of the New York cash session on a New York date.
/// `None` on Saturday and Sunday.
fn new_york_cash_window_on_day(day: i64) -> Option<(i64, i64)> {
    // Monday to Friday only: 0 is Sunday, 6 is Saturday.
    if matches!(weekday(day), 0 | 6) {
        return None;
    }
    // The clock changes at 06:00 and 07:00 UTC, so the offset at noon UTC is
    // the offset for the whole session.
    let midnight = day.saturating_mul(MS_PER_DAY);
    let offset = offset_hours_at_ms(midnight.saturating_add(12 * MS_PER_HOUR));
    let local_to_utc = |minutes: i64| {
        midnight
            .saturating_add(minutes.saturating_mul(MS_PER_MINUTE))
            .saturating_sub(offset.saturating_mul(MS_PER_HOUR))
    };
    Some((
        local_to_utc(NY_OPEN_MIN_OF_DAY),
        local_to_utc(NY_CLOSE_MIN_OF_DAY),
    ))
}

/// UTC start and end of the week (Monday to Monday) that holds a UTC day.
fn week_window_on_day(day: i64) -> (i64, i64) {
    // Monday is weekday 1, so `(weekday + 6) % 7` counts days since Monday.
    let monday = day.saturating_sub((weekday(day) + 6) % 7);
    let start = monday.saturating_mul(MS_PER_DAY);
    (start, start.saturating_add(MS_PER_WEEK))
}

/// 0 = Sunday ... 6 = Saturday. 1970-01-01 was a Thursday (4).
fn weekday(days_since_epoch: i64) -> i64 {
    (days_since_epoch + 4).rem_euclid(7)
}

/// Day number of the first Sunday of a month.
fn first_sunday(year: i64, month: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    first + (7 - weekday(first)) % 7
}

fn second_sunday_of_march(year: i64) -> i64 {
    first_sunday(year, 3) + 7
}

fn first_sunday_of_november(year: i64) -> i64 {
    first_sunday(year, 11)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (month 1 to 12).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Year, month and day for a count of days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NY: SessionKind = SessionKind::NewYorkCash;

    /// Test helper: UTC instant from a calendar date and time.
    fn utc(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> UnixMs {
        let ms = days_from_civil(year, month, day) * MS_PER_DAY
            + hour * MS_PER_HOUR
            + minute * MS_PER_MINUTE;
        UnixMs::new(u64::try_from(ms).expect("test instant is after 1970"))
    }

    fn window_of(start: UnixMs, end: UnixMs) -> SessionWindow {
        SessionWindow { start, end }
    }

    #[test]
    fn offsets_switch_at_the_dst_instants() {
        assert_eq!(new_york_offset_hours(utc(2024, 3, 10, 6, 59)), -5);
        assert_eq!(new_york_offset_hours(utc(2024, 3, 10, 7, 0)), -4);
        assert_eq!(new_york_offset_hours(utc(2024, 11, 3, 5, 59)), -4);
        assert_eq!(new_york_offset_hours(utc(2024, 11, 3, 6, 0)), -5);
        assert_eq!(new_york_offset_hours(utc(2024, 1, 15, 12, 0)), -5);
        assert_eq!(new_york_offset_hours(utc(2024, 7, 15, 12, 0)), -4);
    }

    #[test]
    fn monday_winter_session_is_1430_to_2100_utc() {
        assert_eq!(
            session_containing(NY, utc(2024, 1, 15, 15, 0)),
            Some(window_of(utc(2024, 1, 15, 14, 30), utc(2024, 1, 15, 21, 0)))
        );
    }

    #[test]
    fn monday_after_the_march_switch_is_1330_to_2000_utc() {
        assert_eq!(
            session_containing(NY, utc(2024, 3, 11, 15, 0)),
            Some(window_of(utc(2024, 3, 11, 13, 30), utc(2024, 3, 11, 20, 0)))
        );
    }

    #[test]
    fn friday_in_november_is_summer_time() {
        assert_eq!(
            session_containing(NY, utc(2024, 11, 1, 15, 0)),
            Some(window_of(utc(2024, 11, 1, 13, 30), utc(2024, 11, 1, 20, 0)))
        );
    }

    #[test]
    fn weekends_and_times_outside_the_session_give_none() {
        assert_eq!(session_containing(NY, utc(2024, 3, 10, 14, 0)), None);
        assert_eq!(session_containing(NY, utc(2024, 3, 9, 15, 0)), None);
        assert_eq!(session_containing(NY, utc(2024, 1, 15, 13, 0)), None);
        assert_eq!(session_containing(NY, utc(2024, 1, 15, 21, 0)), None);
    }

    #[test]
    fn session_after_finds_the_next_weekday() {
        assert_eq!(
            session_after(NY, utc(2024, 1, 15, 14, 30)),
            Some(window_of(utc(2024, 1, 16, 14, 30), utc(2024, 1, 16, 21, 0)))
        );
        assert_eq!(
            session_after(NY, utc(2024, 1, 19, 14, 30)),
            Some(window_of(utc(2024, 1, 22, 14, 30), utc(2024, 1, 22, 21, 0)))
        );
    }

    #[test]
    fn session_after_finds_a_session_from_a_time_the_daily_grid_misses() {
        // 21:30 UTC is after the winter close, so a 24 h step from here never
        // lands inside a session. The next one is found by date anyway.
        assert_eq!(
            session_after(NY, utc(2024, 1, 15, 21, 30)),
            Some(window_of(utc(2024, 1, 16, 14, 30), utc(2024, 1, 16, 21, 0)))
        );
    }

    #[test]
    fn overlapping_range_from_friday_to_monday_gives_two_sessions() {
        let windows = windows_overlapping(NY, utc(2024, 1, 19, 0, 0), utc(2024, 1, 22, 0, 0));
        assert_eq!(windows.len(), 1);
        let windows = windows_overlapping(NY, utc(2024, 1, 19, 0, 0), utc(2024, 1, 23, 0, 0));
        assert_eq!(
            windows,
            vec![window_of(utc(2024, 1, 19, 14, 30), utc(2024, 1, 19, 21, 0))]
                .into_iter()
                .chain([window_of(utc(2024, 1, 22, 14, 30), utc(2024, 1, 22, 21, 0))])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn overlapping_range_is_half_open_and_empty_when_reversed() {
        let windows = windows_overlapping(NY, utc(2024, 1, 15, 21, 0), utc(2024, 1, 15, 22, 0));
        assert!(windows.is_empty());
        assert!(windows_overlapping(NY, utc(2024, 1, 16, 0, 0), utc(2024, 1, 15, 0, 0)).is_empty());
        assert!(windows_overlapping(NY, UnixMs::new(u64::MAX), UnixMs::new(0)).is_empty());
    }

    #[test]
    fn huge_range_does_not_panic_and_is_bounded() {
        let windows = windows_overlapping(NY, UnixMs::ZERO, UnixMs::new(u64::MAX));
        assert!(!windows.is_empty());
        assert!(windows.len() <= MAX_SCAN_DAYS as usize);
    }

    /// A DST switch date: `(month, day)`.
    type MonthDay = (i64, i64);

    /// Switch dates from an independent table: (year, DST start Sunday, DST end Sunday).
    const DST_TABLE: [(i64, MonthDay, MonthDay); 9] = [
        (2019, (3, 10), (11, 3)),
        (2020, (3, 8), (11, 1)),
        (2021, (3, 14), (11, 7)),
        (2022, (3, 13), (11, 6)),
        (2023, (3, 12), (11, 5)),
        (2024, (3, 10), (11, 3)),
        (2025, (3, 9), (11, 2)),
        (2026, (3, 8), (11, 1)),
        (2027, (3, 14), (11, 7)),
    ];

    #[test]
    fn dst_switch_dates_match_the_table() {
        for (year, (start_month, start_day), (end_month, end_day)) in DST_TABLE {
            let start_sunday = days_from_civil(year, start_month, start_day);
            let end_sunday = days_from_civil(year, end_month, end_day);
            assert_eq!(weekday(start_sunday), 0, "{year} DST start is a Sunday");
            assert_eq!(weekday(end_sunday), 0, "{year} DST end is a Sunday");
            assert_eq!(second_sunday_of_march(year), start_sunday, "{year}");
            assert_eq!(first_sunday_of_november(year), end_sunday, "{year}");
            assert_eq!(
                new_york_offset_hours(utc(year, start_month, start_day, 6, 59)),
                -5
            );
            assert_eq!(
                new_york_offset_hours(utc(year, start_month, start_day, 7, 0)),
                -4
            );
            assert_eq!(
                new_york_offset_hours(utc(year, end_month, end_day, 5, 59)),
                -4
            );
            assert_eq!(
                new_york_offset_hours(utc(year, end_month, end_day, 6, 0)),
                -5
            );
        }
    }

    #[test]
    fn every_window_from_2019_to_2027_is_6_5_hours_on_a_weekday() {
        let from = utc(2019, 1, 1, 0, 0);
        let to = utc(2028, 1, 1, 0, 0);
        let windows = windows_overlapping(NY, from, to);
        assert!(windows.len() > 2_000);
        for session in windows {
            let length = session.end.as_u64() - session.start.as_u64();
            assert_eq!(length, 6 * 3_600_000 + 30 * 60_000, "{session:?}");
            let (year, month, day) = civil_from_days(to_i64(session.start).div_euclid(MS_PER_DAY));
            let day_index = days_from_civil(year, month, day);
            assert!(!matches!(weekday(day_index), 0 | 6), "{session:?}");
            let offset = new_york_offset_hours(session.start);
            let open_hour = if offset == -4 { 13 } else { 14 };
            assert_eq!(session.start, utc(year, month, day, open_hour, 30));
        }
    }

    #[test]
    fn display_name_is_new_york_session() {
        assert_eq!(NY.to_string(), "New York session");
        assert_eq!(SessionKind::Week.to_string(), "Week");
    }

    const WEEK: SessionKind = SessionKind::Week;

    #[test]
    fn week_runs_monday_to_monday_utc() {
        let monday = utc(2024, 1, 15, 0, 0);
        let next_monday = utc(2024, 1, 22, 0, 0);
        // Monday 00:00 starts a week; Sunday 23:59 still belongs to the last one.
        assert_eq!(
            session_containing(WEEK, monday),
            Some(window_of(monday, next_monday))
        );
        assert_eq!(
            session_containing(WEEK, utc(2024, 1, 21, 23, 59)),
            Some(window_of(monday, next_monday))
        );
        assert_eq!(
            session_containing(WEEK, utc(2024, 1, 14, 23, 59)),
            Some(window_of(utc(2024, 1, 8, 0, 0), monday))
        );
    }

    #[test]
    fn week_crosses_the_year_end() {
        // 2024-12-30 is a Monday and 2025-01-06 the next one.
        assert_eq!(
            session_containing(WEEK, utc(2024, 12, 31, 12, 0)),
            Some(window_of(utc(2024, 12, 30, 0, 0), utc(2025, 1, 6, 0, 0)))
        );
        assert_eq!(
            session_after(WEEK, utc(2024, 12, 30, 0, 0)),
            Some(window_of(utc(2025, 1, 6, 0, 0), utc(2025, 1, 13, 0, 0)))
        );
    }

    #[test]
    fn week_session_after_is_the_next_week_even_from_its_own_start() {
        assert_eq!(
            session_after(WEEK, utc(2024, 1, 15, 0, 0)),
            Some(window_of(utc(2024, 1, 22, 0, 0), utc(2024, 1, 29, 0, 0)))
        );
        assert_eq!(
            session_after(WEEK, utc(2024, 1, 17, 9, 0)),
            Some(window_of(utc(2024, 1, 22, 0, 0), utc(2024, 1, 29, 0, 0)))
        );
    }

    #[test]
    fn week_overlapping_is_half_open() {
        assert_eq!(
            windows_overlapping(WEEK, utc(2024, 1, 15, 0, 0), utc(2024, 1, 22, 0, 0)),
            vec![window_of(utc(2024, 1, 15, 0, 0), utc(2024, 1, 22, 0, 0))]
        );
        let windows = windows_overlapping(WEEK, utc(2024, 12, 31, 0, 0), utc(2025, 1, 14, 0, 0));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].start, utc(2024, 12, 30, 0, 0));
        assert_eq!(windows[2].end, utc(2025, 1, 20, 0, 0));
    }

    #[test]
    fn civil_dates_round_trip() {
        for days in [-1_000, 0, 1, 10_957, 19_737, 60_000] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days);
        }
    }
}
