import json
import socket
import subprocess
import sys
from pathlib import Path

import numpy as np
import pandas as pd
import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import list_strategies  # noqa: E402

freqtrade = pytest.importorskip("freqtrade")
import export_signals  # noqa: E402

TOY = '''
from freqtrade.strategy import IStrategy
from signal_bus_mixin import SignalBusMixin


class {name}(IStrategy, SignalBusMixin):
    INTERFACE_VERSION = 3
    timeframe = "1h"
    stoploss = -0.1
    minimal_roi = {{"0": 0.2}}
    startup_candle_count = 30

    def populate_indicators(self, df, metadata):
        df["mean"] = df["close"].rolling(10).mean()
        df["next"] = df["close"].shift({shift})
        df["bus"] = self._load_signals()["sentiment_score"]
        {extra}
        return df

    def populate_entry_trend(self, df, metadata):
        df.loc[df["next"] > df["mean"], "enter_long"] = 1
        return df

    def populate_exit_trend(self, df, metadata):
        df.loc[df["next"] < df["mean"], "exit_long"] = 1
        return df
'''

HIGHER = '''
        higher = self.dp.get_pair_dataframe(metadata["pair"], "4h")[["date", "close"]]
        higher = higher.rename(columns={"close": "close_4h"})
        df["close_4h"] = df.merge(higher, on="date", how="left")["close_4h"].ffill()
'''


def candles(rows=400, start="2024-01-01"):
    rng = np.random.default_rng(7)
    close = 100 * np.exp(np.cumsum(rng.normal(0, 0.01, rows)))
    opened = np.r_[100.0, close[:-1]]
    return pd.DataFrame({
        "date": pd.date_range(start, periods=rows, freq="1h", tz="UTC"),
        "open": opened, "high": np.maximum(opened, close) * 1.002,
        "low": np.minimum(opened, close) * 0.998, "close": close,
        "volume": rng.uniform(1, 10, rows),
    })


@pytest.fixture
def repo(tmp_path):
    strategies = tmp_path / "user_data" / "strategies"
    (strategies / "_archived" / "lookahead_x").mkdir(parents=True)
    (tmp_path / "user_data" / "data" / "binance" / "futures").mkdir(parents=True)
    candles().to_feather(
        tmp_path / "user_data" / "data" / "binance" / "futures" / "BTC_USDT_USDT-1h-futures.feather")
    (strategies / "clean.py").write_text(TOY.format(name="Clean", shift=1, extra="pass"))
    (strategies / "peek.py").write_text(TOY.format(name="Peek", shift=-1, extra="pass"))
    (strategies / "merge.py").write_text(TOY.format(name="Merge", shift=1, extra=HIGHER.strip()))
    (strategies / "_archived" / "lookahead_x" / "old.py").write_text(
        TOY.format(name="Old", shift=1, extra="pass"))
    return tmp_path


def run(repo, name, *extra):
    out = repo / f"{name}.jsonl"
    done = subprocess.run(
        [sys.executable, str(HERE / "export_signals.py"), "--algotrading", str(repo),
         "--strategy", name, "--pair", "BTC/USDT:USDT", "--out", str(out), *extra],
        capture_output=True, text=True)
    assert done.returncode == 0, done.stderr
    lines = [json.loads(line) for line in out.read_text().splitlines()]
    return lines[0], lines[1:]


def test_clean_strategy_passes(repo):
    header, signals = run(repo, "Clean")
    assert header["schema"] == "flowsurface-signals-v1"
    assert header["lookahead"]["status"] == "clean"
    assert header["lookahead"]["points"] == 25
    assert header["bars"] == 400 - 30
    assert signals
    assert [s["t"] for s in signals] == sorted(s["t"] for s in signals)
    assert {s["side"] for s in signals} == {"long"}


def test_future_shift_is_caught(repo):
    header, _ = run(repo, "Peek")
    assert header["lookahead"]["status"] == "biased"
    assert header["lookahead"]["signal_mismatches"] > 0


def test_raw_higher_timeframe_merge_is_caught(repo):
    header, _ = run(repo, "Merge")
    assert header["lookahead"]["status"] == "biased"
    assert header["lookahead"]["columns"] == ["close_4h"]
    assert header["informative"]["BTC/USDT:USDT 4h"] == {"resampled_from": "1h"}


def test_no_points_means_unchecked(repo):
    header, _ = run(repo, "Clean", "--lookahead-points", "0")
    assert header["lookahead"]["status"] == "unchecked"


def test_archived_needs_the_flag(repo):
    with pytest.raises(export_signals.ExportError):
        export_signals.find_strategy(repo, "Old")
    header, _ = run(repo, "Old", "--include-archived")
    assert header["archived"] and header["quarantined"]


def test_catalogue_reads_without_importing(repo):
    bomb = "raise SystemExit('imported')\nclass Child(Clean):\n    timeframe = '4h'\n"
    (repo / "user_data" / "strategies" / "child.py").write_text(bomb)
    found = {s["name"]: s for s in list_strategies.catalogue(repo)}
    assert found["Child"]["timeframe"] == "4h"
    assert found["Child"]["stoploss"] == -0.1
    assert found["Old"]["quarantined"] and found["Old"]["archived"]


def test_resample_drops_the_open_bucket():
    four = export_signals.resample(candles(11), "4h", "1h")
    assert len(four) == 2
    assert four["close"].iloc[1] == candles(11)["close"].iloc[7]


def test_provider_shows_only_closed_candles(repo):
    store = export_signals.CandleStore(repo, "1h")
    begin = pd.Timestamp("2024-01-01", tz="UTC")
    provider = export_signals.LocalDataProvider(
        store, ["BTC/USDT:USDT"], "1h", 0, begin, begin + pd.Timedelta("7h"), None)
    assert len(provider.get_pair_dataframe("BTC/USDT:USDT", "4h")) == 1
    assert len(provider.get_pair_dataframe("BTC/USDT:USDT")) == 7


def test_partial_higher_timeframe_file_is_replaced(repo):
    folder = repo / "user_data" / "data" / "binance" / "futures"
    export_signals.resample(candles(), "4h", "1h").iloc[60:].to_feather(
        folder / "BTC_USDT_USDT-4h-futures.feather")
    store = export_signals.CandleStore(repo, "1h")
    assert len(store.get("BTC/USDT:USDT", "4h")) == 100
    assert "file covers only" in store.used["BTC/USDT:USDT 4h"]["reason"]


def test_missing_and_changed_other_pairs_are_noticed(repo):
    store = export_signals.CandleStore(repo, "1h")
    assert store.get("ETH/USDT:USDT", "1h").empty
    assert store.missing == {"ETH/USDT:USDT 1h"}
    header = {"timeframe": "1h", "missing_data": sorted(store.missing), "informative": {}}
    assert export_signals.inputs_unchanged(repo, header)

    path = repo / "user_data" / "data" / "binance" / "futures" / "ETH_USDT_USDT-1h-futures.feather"
    candles().to_feather(path)
    assert not export_signals.inputs_unchanged(repo, header)

    store = export_signals.CandleStore(repo, "1h")
    store.get("ETH/USDT:USDT", "1h")
    header = {"timeframe": "1h", "missing_data": [], "informative": store.used}
    assert export_signals.inputs_unchanged(repo, header)
    candles(50).to_feather(path)
    assert not export_signals.inputs_unchanged(repo, header)


def test_network_is_refused():
    code = ("import sys; sys.path.insert(0, sys.argv[1]); import export_signals, socket\n"
            "export_signals.block_network()\n"
            "socket.create_connection(('127.0.0.1', 9))")
    done = subprocess.run([sys.executable, "-c", code, str(HERE)], capture_output=True, text=True)
    assert "network access is disabled" in done.stderr


UNFINISHED_4H = '''
import pandas as pd
from freqtrade.strategy import IStrategy
from signal_bus_mixin import SignalBusMixin
import talib.abstract as ta


class {name}(IStrategy, SignalBusMixin):
    """Same pattern as MacdRsiStrategy: 4h values placed on the 1h row with the same date.

    A 4h bar is stamped with its opening time, so the 1h row at that time would see
    indicator values that need the 4h bar's later hours.
    """
    INTERFACE_VERSION = 3
    timeframe = "1h"
    stoploss = -0.1
    minimal_roi = {{"0": 0.2}}
    startup_candle_count = 30

    def populate_indicators(self, df, metadata):
        df["mean"] = df["close"].rolling(10).mean()
        inf = self.dp.get_pair_dataframe(metadata["pair"], "4h")
        inf["ema_4h"] = ta.EMA(inf, timeperiod=5)
        inf = inf[["date", "ema_4h"]]
        df = pd.merge(df, inf, on="date", how="left")
        df["ema_4h"] = df["ema_4h"].ffill()
        return df

    def populate_entry_trend(self, df, metadata):
        df.loc[df["close"] > df["ema_4h"], "enter_long"] = 1
        return df

    def populate_exit_trend(self, df, metadata):
        df.loc[df["close"] < df["mean"], "exit_long"] = 1
        return df
'''

CORRECT_4H = '''
from freqtrade.strategy import IStrategy, merge_informative_pair
from signal_bus_mixin import SignalBusMixin
import talib.abstract as ta


class {name}(IStrategy, SignalBusMixin):
    INTERFACE_VERSION = 3
    timeframe = "1h"
    stoploss = -0.1
    minimal_roi = {{"0": 0.2}}
    startup_candle_count = 30

    def populate_indicators(self, df, metadata):
        df["mean"] = df["close"].rolling(10).mean()
        inf = self.dp.get_pair_dataframe(metadata["pair"], "4h")
        inf["ema"] = ta.EMA(inf, timeperiod=5)
        return merge_informative_pair(df, inf[["date", "close", "ema"]], self.timeframe, "4h",
                                      ffill=True)

    def populate_entry_trend(self, df, metadata):
        df.loc[df["close"] > df["ema_4h"], "enter_long"] = 1
        return df

    def populate_exit_trend(self, df, metadata):
        df.loc[df["close"] < df["mean"], "exit_long"] = 1
        return df
'''

PACKAGE_USER = '''
from freqtrade.strategy import IStrategy
from signal_bus_mixin import SignalBusMixin
from helpers_pkg.maths import double


class {name}(IStrategy, SignalBusMixin):
    INTERFACE_VERSION = 3
    timeframe = "1h"
    stoploss = -0.1
    minimal_roi = {{"0": 0.2}}
    startup_candle_count = 30

    def populate_indicators(self, df, metadata):
        df["mean"] = double(df["close"].rolling(10).mean()) / 2
        return df

    def populate_entry_trend(self, df, metadata):
        df.loc[df["close"] > df["mean"], "enter_long"] = 1
        return df

    def populate_exit_trend(self, df, metadata):
        df.loc[df["close"] < df["mean"], "exit_long"] = 1
        return df
'''


def test_unfinished_4h_candle_is_caught(repo):
    (repo / "user_data" / "strategies" / "unfinished.py").write_text(
        UNFINISHED_4H.format(name="Unfinished"))
    header, _ = run(repo, "Unfinished")
    assert header["lookahead"]["status"] == "biased"
    assert "ema_4h" in header["lookahead"]["columns"]


def test_correct_merge_informative_pair_is_clean(repo):
    (repo / "user_data" / "strategies" / "correct4h.py").write_text(
        CORRECT_4H.format(name="Correct4h"))
    header, signals = run(repo, "Correct4h")
    assert header["lookahead"]["status"] == "clean", header["lookahead"]
    assert header["informative"]["BTC/USDT:USDT 4h"] == {"resampled_from": "1h"}


def test_local_package_is_copied_and_runs(repo):
    package = repo / "user_data" / "strategies" / "helpers_pkg"
    package.mkdir()
    (package / "__init__.py").write_text("")
    (package / "maths.py").write_text("def double(x):\n    return x * 2\n")
    (repo / "user_data" / "strategies" / "pkguse.py").write_text(
        PACKAGE_USER.format(name="PkgUse"))
    header, _ = run(repo, "PkgUse")
    assert header["lookahead"]["status"] == "clean"
    assert "helpers_pkg" in header["helper_sha256"]


def test_missing_module_gives_a_plain_reason(repo):
    (repo / "user_data" / "strategies" / "needy.py").write_text(
        TOY.format(name="Needy", shift=1, extra="pass").replace(
            "from signal_bus_mixin", "from no_such_module import thing\nfrom signal_bus_mixin"))
    done = subprocess.run(
        [sys.executable, str(HERE / "export_signals.py"), "--algotrading", str(repo),
         "--strategy", "Needy", "--pair", "BTC/USDT:USDT", "--out", str(repo / "x.jsonl")],
        capture_output=True, text=True)
    assert done.returncode == 2
    assert "needs module no_such_module" in done.stderr
    assert "Traceback" not in done.stderr


def test_header_records_neutral_settings(repo):
    header, _ = run(repo, "Clean")
    assert header["neutralised"]["shared_config_dir"] == "empty folder"
    assert header["fingerprint"]
    assert header["timeframe_override"] is False
