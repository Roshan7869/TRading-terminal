//! Candles kept around a closed paper trade, so the journal can show the chart
//! as it was when the trade happened.
//!
//! A snapshot is cut from klines already on screen: 40 bars before the bar
//! holding the entry, through 20 bars after the bar holding the exit. Windows
//! longer than [`MAX_BARS`] are merged into fewer, coarser OHLC bars.

use crate::journal::TradeEpisode;
use exchange::{Kline, UnixMs, unit::Price};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub const SCHEMA_VERSION: u32 = 1;
/// Bars kept before the bar holding the entry.
const BARS_BEFORE_ENTRY: usize = 40;
/// Bars kept after the bar holding the exit.
pub const BARS_AFTER_EXIT: usize = 20;
/// Most bars one snapshot holds; longer windows are merged.
pub const MAX_BARS: usize = 240;

/// One OHLC bar of a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotBar {
    pub time: UnixMs,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
}

/// Candles around one paper trade, as the chart showed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeSnapshot {
    pub schema_version: u32,
    /// Ledger index of the episode's opening fill; with `opened`, the trade's identity.
    pub open_ledger_index: u64,
    pub opened: UnixMs,
    pub closed: Option<UnixMs>,
    /// Width of one bar. Scaled up when bars were merged.
    pub timeframe_ms: u64,
    /// Original-timeframe bars captured after the exit bar, at most 20.
    pub after_close_bars: u32,
    pub bars: Vec<SnapshotBar>,
}

fn file_name_for(opened: UnixMs, open_ledger_index: u64) -> String {
    format!("{}-{}.json", opened.as_u64(), open_ledger_index)
}

/// Index of the item whose span `[time, time + timeframe_ms)` holds `at`.
/// `items` must be sorted by time.
fn covering_index<T>(
    items: &[T],
    time: impl Fn(&T) -> UnixMs,
    at: u64,
    timeframe_ms: u64,
) -> Option<usize> {
    let after = items.partition_point(|item| time(item).as_u64() <= at);
    let index = after.checked_sub(1)?;
    (at < time(&items[index]).as_u64().saturating_add(timeframe_ms)).then_some(index)
}

fn merge(chunk: &[Kline]) -> SnapshotBar {
    let first = chunk[0];
    let last = chunk[chunk.len() - 1];
    SnapshotBar {
        time: first.time,
        open: first.open,
        high: chunk.iter().map(|k| k.high).max().unwrap_or(first.high),
        low: chunk.iter().map(|k| k.low).min().unwrap_or(first.low),
        close: last.close,
    }
}

impl TradeSnapshot {
    /// Cuts the window around `episode` from `klines`, which must be sorted by
    /// time and hold bars of `timeframe_ms`. `None` when no bar covers the entry.
    pub fn capture(
        episode: &TradeEpisode,
        timeframe_ms: u64,
        klines: impl Iterator<Item = Kline>,
    ) -> Option<Self> {
        if timeframe_ms == 0 {
            return None;
        }
        let klines: Vec<Kline> = klines.collect();
        let entry = covering_index(
            &klines,
            |k| k.time,
            episode.open_time.as_u64(),
            timeframe_ms,
        )?;
        let exit = episode.close_time.and_then(|closed| {
            let after = klines.partition_point(|k| k.time.as_u64() <= closed.as_u64());
            after.checked_sub(1)
        });
        let last = klines.len() - 1;
        let end = match exit {
            Some(exit) => (exit + BARS_AFTER_EXIT).min(last),
            None => last,
        };
        let start = entry.saturating_sub(BARS_BEFORE_ENTRY);
        let window = &klines[start..=end];
        let after_close_bars = exit.map_or(0, |exit| end - exit) as u32;

        let factor = window.len().div_ceil(MAX_BARS).max(1);
        let bars = window.chunks(factor).map(merge).collect();
        Some(Self {
            schema_version: SCHEMA_VERSION,
            open_ledger_index: episode.open_ledger_index,
            opened: episode.open_time,
            closed: episode.close_time,
            timeframe_ms: timeframe_ms * factor as u64,
            after_close_bars,
            bars,
        })
    }

    /// Whether the window holds the full set of bars after the exit.
    pub fn is_complete(&self) -> bool {
        self.after_close_bars as usize >= BARS_AFTER_EXIT
    }

    /// Whether this holds everything `old` does, so it may replace it. Both
    /// must come from the same chart timeframe.
    pub fn extends(&self, old: &Self) -> bool {
        self.after_close_bars >= old.after_close_bars
            && match (self.bars.first(), old.bars.first()) {
                (Some(new), Some(old)) => new.time <= old.time,
                _ => false,
            }
    }

    /// Whether this snapshot belongs to `episode`.
    pub fn matches(&self, episode: &TradeEpisode) -> bool {
        self.open_ledger_index == episode.open_ledger_index && self.opened == episode.open_time
    }

    /// Index in `bars` of the bar holding `time`, if any.
    pub fn bar_index_at(&self, time: UnixMs) -> Option<usize> {
        covering_index(&self.bars, |bar| bar.time, time.as_u64(), self.timeframe_ms)
    }

    pub fn file_name(&self) -> String {
        file_name_for(self.opened, self.open_ledger_index)
    }

    /// Writes the snapshot into `dir` through a temp file, so a reader never
    /// sees a partial file.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let path = dir.join(self.file_name());
        let temp = path.with_extension(format!(
            "json.{}.tmp",
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let json = serde_json::to_vec(self).map_err(|e| format!("cannot encode snapshot: {e}"))?;
        let written = std::fs::File::create(&temp).and_then(|mut file| {
            file.write_all(&json)?;
            file.sync_all()
        });
        let result = written.and_then(|()| std::fs::rename(&temp, &path));
        result.map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            format!("cannot write {}: {e}", path.display())
        })
    }

    /// Reads the snapshot saved for `episode`. `Ok(None)` when there is none;
    /// an error when the file is corrupt, invalid or belongs to another trade.
    pub fn load(dir: &Path, episode: &TradeEpisode) -> Result<Option<Self>, String> {
        let path = dir.join(file_name_for(episode.open_time, episode.open_ledger_index));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let snapshot: Self = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} is corrupt: {e}", path.display()))?;
        snapshot
            .validate()
            .map_err(|e| format!("{} is invalid: {e}", path.display()))?;
        if !snapshot.matches(episode) {
            return Err(format!("{} belongs to another trade", path.display()));
        }
        Ok(Some(snapshot))
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(format!("unknown schema version {}", self.schema_version));
        }
        if self.timeframe_ms == 0 {
            return Err("timeframe is zero".to_owned());
        }
        if self.bars.is_empty() || self.bars.len() > MAX_BARS {
            return Err(format!(
                "{} bars, expected 1 to {MAX_BARS}",
                self.bars.len()
            ));
        }
        for (i, bar) in self.bars.iter().enumerate() {
            let prices = [bar.open, bar.high, bar.low, bar.close];
            if prices.iter().any(|p| p.units <= 0) {
                return Err(format!("bar {i} has a non-positive price"));
            }
            if bar.low > bar.high || bar.open < bar.low || bar.open > bar.high {
                return Err(format!("bar {i} is out of order"));
            }
            if bar.close < bar.low || bar.close > bar.high {
                return Err(format!("bar {i} close is outside its range"));
            }
            if i > 0 && bar.time <= self.bars[i - 1].time {
                return Err(format!("bar {i} is not after the bar before it"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::PaperPositionSide;
    use exchange::{Ticker, TickerInfo, Volume, adapter::Exchange, unit::Qty};

    const MIN: u64 = 60_000;

    fn episode(open_ms: u64, close_ms: Option<u64>) -> TradeEpisode {
        TradeEpisode {
            instrument: TickerInfo::new(
                Ticker::new("BTCUSDT", Exchange::BinanceLinear),
                0.1,
                0.001,
                None,
            )
            .instrument_id(),
            side: PaperPositionSide::Long,
            open_ledger_index: 7,
            open_time: UnixMs::new(open_ms),
            close_time: close_ms.map(UnixMs::new),
            entry_qty: Qty::from_units(100_000_000),
            avg_entry_price: Price::from_units(10_000),
            avg_exit_price: close_ms.map(|_| Price::from_units(10_100)),
            gross_pnl_cents: 0,
            fees_cents: 0,
            funding_cents: 0,
            net_pnl_cents: 0,
            fill_count: 2,
            setup: None,
            ambiguity_flags: Vec::new(),
            strategy: None,
        }
    }

    /// Bar `i` opens at `i * MIN` with prices that rise with `i`.
    fn kline(i: u64) -> Kline {
        let base = 10_000 + i as i64 * 10;
        Kline {
            time: UnixMs::new(i * MIN),
            open: Price::from_units(base),
            high: Price::from_units(base + 20),
            low: Price::from_units(base - 10),
            close: Price::from_units(base + 5),
            volume: Volume::TotalOnly(Qty::from_units(100_000_000)),
        }
    }

    #[test]
    fn capture_keeps_40_bars_before_entry_and_20_after_exit() {
        let klines: Vec<Kline> = (0..200).map(kline).collect();
        let ep = episode(100 * MIN + 10_000, Some(110 * MIN + 5_000));
        let snap = TradeSnapshot::capture(&ep, MIN, klines.iter().copied()).expect("captured");

        assert_eq!(snap.bars.len(), 71, "bars 60..=130");
        assert_eq!(snap.bars[0].time, UnixMs::new(60 * MIN));
        assert_eq!(snap.bars[70].time, UnixMs::new(130 * MIN));
        assert_eq!(snap.timeframe_ms, MIN);
        assert_eq!(snap.bar_index_at(ep.open_time), Some(40));
        assert!(snap.is_complete());

        // Exit four bars before the data ends: the window stops at the newest bar.
        let late = episode(100 * MIN, Some(195 * MIN));
        let partial = TradeSnapshot::capture(&late, MIN, klines.iter().copied()).expect("late");
        assert_eq!(partial.after_close_bars, 4);
        assert!(!partial.is_complete());

        // An open trade runs to the newest bar.
        let open = episode(100 * MIN, None);
        let live = TradeSnapshot::capture(&open, MIN, klines.iter().copied()).expect("open");
        assert_eq!(
            live.bars.last().map(|b| b.time),
            Some(UnixMs::new(199 * MIN))
        );
        assert_eq!(live.after_close_bars, 0);
    }

    #[test]
    fn long_windows_merge_to_at_most_240_ohlc_bars() {
        let klines: Vec<Kline> = (0..600).map(kline).collect();
        // Window 60..=520 is 461 bars: the smallest factor that fits is 2.
        let ep = episode(100 * MIN, Some(500 * MIN));
        let snap = TradeSnapshot::capture(&ep, MIN, klines.iter().copied()).expect("captured");

        assert_eq!(snap.bars.len(), 231);
        assert!(snap.bars.len() <= MAX_BARS);
        assert_eq!(snap.timeframe_ms, 2 * MIN);
        let (first, second) = (klines[60], klines[61]);
        let merged = snap.bars[0];
        assert_eq!(merged.time, first.time);
        assert_eq!(merged.open, first.open);
        assert_eq!(merged.close, second.close);
        assert_eq!(merged.high, first.high.max(second.high));
        assert_eq!(merged.low, first.low.min(second.low));
    }

    #[test]
    fn no_capture_when_no_bar_covers_the_entry() {
        // Bar 100 is missing, so the entry at 100 min + 10 s falls in a gap.
        let klines = (0..200).filter(|&i| i != 100).map(kline);
        let ep = episode(100 * MIN + 10_000, Some(110 * MIN));
        assert!(TradeSnapshot::capture(&ep, MIN, klines).is_none());
        let after_data = episode(500 * MIN, None);
        assert!(TradeSnapshot::capture(&after_data, MIN, (0..200).map(kline)).is_none());
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("trade-snapshot-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn save_and_load_round_trip_in_a_temp_dir() {
        let dir = temp_dir("round-trip");
        let ep = episode(100 * MIN + 10_000, Some(110 * MIN + 5_000));
        let snap = TradeSnapshot::capture(&ep, MIN, (0..200).map(kline)).expect("captured");

        assert_eq!(
            TradeSnapshot::load(&dir, &ep),
            Ok(None),
            "nothing saved yet"
        );
        snap.save(&dir).expect("save");
        assert_eq!(TradeSnapshot::load(&dir, &ep), Ok(Some(snap.clone())));
        assert!(dir.join(snap.file_name()).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_corrupt_mismatched_and_invalid_files() {
        let dir = temp_dir("rejects");
        std::fs::create_dir_all(&dir).expect("dir");
        let ep = episode(100 * MIN + 10_000, Some(110 * MIN + 5_000));
        let other = episode(101 * MIN + 10_000, Some(110 * MIN + 5_000));
        let snap = TradeSnapshot::capture(&ep, MIN, (0..200).map(kline)).expect("captured");
        let path_of =
            |ep: &TradeEpisode| dir.join(file_name_for(ep.open_time, ep.open_ledger_index));

        // Another trade's snapshot stored under this trade's name.
        std::fs::write(path_of(&other), serde_json::to_vec(&snap).unwrap()).unwrap();
        assert!(TradeSnapshot::load(&dir, &other).is_err_and(|e| e.contains("another trade")));

        std::fs::write(path_of(&ep), b"{ not json").unwrap();
        assert!(TradeSnapshot::load(&dir, &ep).is_err_and(|e| e.contains("corrupt")));

        // A bar whose low is above its high.
        let mut broken = snap.clone();
        broken.bars[3].low = Price::from_units(broken.bars[3].high.units + 1);
        std::fs::write(path_of(&ep), serde_json::to_vec(&broken).unwrap()).unwrap();
        assert!(TradeSnapshot::load(&dir, &ep).is_err_and(|e| e.contains("invalid")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
