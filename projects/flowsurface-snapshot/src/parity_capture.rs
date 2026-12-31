//! Debug capture of the last bars of one live chart, for parity checks.
//!
//! Compiled only with the `parity-capture` feature. The settings come from
//! the FLOWSURFACE_PARITY_* environment variables, read once. A missing or
//! invalid value turns the capture off.

use data::chart::Basis;
use data::chart::kline::series::KlineSeries;
use exchange::Timeframe;
use exchange::adapter::Exchange;
use std::path::PathBuf;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

/// Most recent bars written to the snapshot file.
const MAX_BARS: usize = 60;
/// Fewest bars a series must hold before a snapshot is taken.
const MIN_BARS: usize = 20;

type Snapshot = (Vec<exchange::Kline>, exchange::SizeUnit, u128);

/// Capture settings read from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    path: PathBuf,
    symbol: String,
    exchange: Exchange,
    timeframe: Timeframe,
}

/// Reads the capture settings through `lookup`. An error names the bad value.
fn parse_config(lookup: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
    let required = |key: &str| {
        lookup(key)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{key} is not set"))
    };

    let path = PathBuf::from(required("FLOWSURFACE_PARITY_SNAPSHOT")?);
    if !path.is_absolute() {
        return Err(format!(
            "FLOWSURFACE_PARITY_SNAPSHOT is not an absolute path: {}",
            path.display()
        ));
    }

    let symbol = required("FLOWSURFACE_PARITY_SYMBOL")?;

    let exchange_name = required("FLOWSURFACE_PARITY_EXCHANGE")?;
    let exchange = Exchange::ALL
        .into_iter()
        .find(|exchange| format!("{exchange:?}") == exchange_name)
        .ok_or_else(|| format!("unknown FLOWSURFACE_PARITY_EXCHANGE: {exchange_name}"))?;

    let timeframe_name = required("FLOWSURFACE_PARITY_TIMEFRAME")?;
    let timeframe = Timeframe::KLINE
        .into_iter()
        .find(|timeframe| timeframe.to_string() == timeframe_name)
        .ok_or_else(|| format!("unknown FLOWSURFACE_PARITY_TIMEFRAME: {timeframe_name}"))?;

    Ok(Config {
        path,
        symbol,
        exchange,
        timeframe,
    })
}

/// Returns the settings, read once. Logs one line when the capture is off.
fn config() -> Option<&'static Config> {
    static CONFIG: OnceLock<Option<Config>> = OnceLock::new();
    CONFIG
        .get_or_init(|| match parse_config(|key| std::env::var(key).ok()) {
            Ok(config) => Some(config),
            Err(reason) => {
                log::warn!("Parity capture is off: {reason}");
                None
            }
        })
        .as_ref()
}

/// Whether a series with this exchange, symbol and basis is the capture target.
fn ticker_matches(config: &Config, exchange: Exchange, symbol: &str, basis: Basis) -> bool {
    basis == Basis::Time(config.timeframe) && exchange == config.exchange && symbol == config.symbol
}

/// Offers the last bars of a live chart for capture. The worker writes them
/// to the snapshot file only while that file is missing.
pub(crate) fn offer_snapshot(series: &[KlineSeries], basis: Basis, captured_ms: u128) {
    static PENDING: AtomicBool = AtomicBool::new(false);
    static SENDER: OnceLock<Option<mpsc::SyncSender<Snapshot>>> = OnceLock::new();

    let Some(config) = config() else { return };
    let sender = SENDER.get_or_init(|| {
        let path = config.path.clone();
        let (sender, receiver) = mpsc::sync_channel::<Snapshot>(1);
        std::thread::spawn(move || {
            loop {
                if !path.exists() {
                    PENDING.store(true, Ordering::Relaxed);
                }
                if let Ok((bars, volume_unit, captured_ms)) =
                    receiver.recv_timeout(Duration::from_secs(1))
                {
                    use std::io::Write;
                    let tmp = path.with_extension(format!("{}.part", uuid::Uuid::new_v4()));
                    let Ok(mut file) = std::fs::File::create_new(&tmp) else {
                        continue;
                    };
                    let rows: Vec<_> = bars.iter().map(|bar| serde_json::json!({
                    "time_ms": bar.time.as_u64(), "open_atoms": bar.open.units,
                    "high_atoms": bar.high.units, "low_atoms": bar.low.units,
                    "close_atoms": bar.close.units, "volume_atoms": bar.volume.total().units,
                    "buy_available": bar.volume.buy_qty().is_some(),
                    "sell_available": bar.volume.sell_qty().is_some()
                })).collect();
                    let json = serde_json::json!({
                        "symbol": config.symbol,
                        "exchange": format!("{:?}", config.exchange),
                        "timeframe": config.timeframe.to_string(),
                        "captured_ms": captured_ms,
                        "volume_unit": format!("{:?}", volume_unit),
                        "bars": rows
                    });
                    let result = writeln!(file, "{json}").and_then(|_| file.flush());
                    drop(file);
                    if let Err(error) = result.and_then(|_| std::fs::hard_link(&tmp, &path)) {
                        log::warn!("Parity snapshot failed: {error}");
                    }
                    let _ = std::fs::remove_file(tmp);
                }
            }
        });
        Some(sender)
    });
    let Some(sender) = sender else { return };

    if !PENDING.load(Ordering::Relaxed) {
        return;
    }
    let Some(series) = series.iter().find(|series| {
        ticker_matches(
            config,
            series.ticker_info.exchange(),
            &series.ticker_info.ticker.to_full_symbol_and_type().0,
            basis,
        )
    }) else {
        return;
    };
    let count = series.point_count();
    if count < MIN_BARS {
        return;
    }
    let bars: Vec<_> = (count.saturating_sub(MAX_BARS)..count)
        .filter_map(|index| series.point_at(index).map(|point| *point.kline))
        .collect();
    if sender
        .try_send((bars, exchange::unit::qty::volume_size_unit(), captured_ms))
        .is_ok()
    {
        PENDING.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    const ALL: [(&str, &str); 4] = [
        ("FLOWSURFACE_PARITY_SNAPSHOT", "/tmp/parity/btc.json"),
        ("FLOWSURFACE_PARITY_SYMBOL", "BTCUSDT"),
        ("FLOWSURFACE_PARITY_EXCHANGE", "BybitLinear"),
        ("FLOWSURFACE_PARITY_TIMEFRAME", "1m"),
    ];

    fn without(key: &str) -> Vec<(&'static str, &'static str)> {
        ALL.into_iter().filter(|(name, _)| *name != key).collect()
    }

    #[test]
    fn config_complete_is_read() {
        let config = parse_config(lookup(&ALL)).expect("complete config");
        assert_eq!(config.path, PathBuf::from("/tmp/parity/btc.json"));
        assert_eq!(config.symbol, "BTCUSDT");
        assert_eq!(config.exchange, Exchange::BybitLinear);
        assert_eq!(config.timeframe, Timeframe::M1);
    }

    #[test]
    fn config_one_missing_is_rejected() {
        for key in [
            "FLOWSURFACE_PARITY_SNAPSHOT",
            "FLOWSURFACE_PARITY_SYMBOL",
            "FLOWSURFACE_PARITY_EXCHANGE",
            "FLOWSURFACE_PARITY_TIMEFRAME",
        ] {
            let error = parse_config(lookup(&without(key))).expect_err(key);
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn config_relative_path_is_rejected() {
        let mut pairs = without("FLOWSURFACE_PARITY_SNAPSHOT");
        pairs.push(("FLOWSURFACE_PARITY_SNAPSHOT", "parity/btc.json"));
        let error = parse_config(lookup(&pairs)).expect_err("relative path");
        assert!(error.contains("absolute"), "{error}");
    }

    #[test]
    fn config_bad_timeframe_is_rejected() {
        let mut pairs = without("FLOWSURFACE_PARITY_TIMEFRAME");
        pairs.push(("FLOWSURFACE_PARITY_TIMEFRAME", "7x"));
        let error = parse_config(lookup(&pairs)).expect_err("bad timeframe");
        assert!(error.contains("7x"), "{error}");
    }

    #[test]
    fn matching_ticker_is_the_target() {
        let config = parse_config(lookup(&ALL)).expect("complete config");
        let basis = Basis::Time(Timeframe::M1);
        assert!(ticker_matches(
            &config,
            Exchange::BybitLinear,
            "BTCUSDT",
            basis
        ));
    }

    #[test]
    fn other_symbol_or_basis_is_not_the_target() {
        let config = parse_config(lookup(&ALL)).expect("complete config");
        let basis = Basis::Time(Timeframe::M1);
        assert!(!ticker_matches(
            &config,
            Exchange::BybitLinear,
            "ETHUSDT",
            basis
        ));
        assert!(!ticker_matches(
            &config,
            Exchange::BinanceLinear,
            "BTCUSDT",
            basis
        ));
        assert!(!ticker_matches(
            &config,
            Exchange::BybitLinear,
            "BTCUSDT",
            Basis::Time(Timeframe::M5)
        ));
    }
}
