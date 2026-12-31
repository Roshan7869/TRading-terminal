import importlib.util
import json
import signal
import subprocess
import sys
import urllib.parse
from pathlib import Path

import numpy as np
import pandas as pd
import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import export_signals  # noqa: E402
import live_worker  # noqa: E402
from live_worker import (  # noqa: E402
    BINANCE, BinanceSource, FolderSource, Journal, Live, LiveError, binance_symbol, check_frame,
    closed_only, next_step, with_retries,
)

needs_freqtrade = pytest.mark.skipif(importlib.util.find_spec("freqtrade") is None,
                                     reason="freqtrade is not installed")

TF = 3_600_000
T0 = 1_700_000_000_000 // TF * TF  # an hour boundary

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
        {extra}
        return df

    def populate_entry_trend(self, df, metadata):
        df.loc[df["next"] > df["mean"], "enter_long"] = 1
        return df

    def populate_exit_trend(self, df, metadata):
        df.loc[df["next"] < df["mean"], "exit_long"] = 1
        return df
'''

HIGHER = '''higher = self.dp.get_pair_dataframe(metadata["pair"], "4h")[["date", "close"]]
        higher = higher.rename(columns={"close": "close_4h"})
        df["close_4h"] = df.merge(higher, on="date", how="left")["close_4h"].ffill()'''

ASKS_ETH = '''df["eth_rows"] = len(self.dp.get_pair_dataframe("ETH/USDT:USDT", "1h"))'''

BLOCKED = '''
import socket
from freqtrade.strategy import IStrategy
from signal_bus_mixin import SignalBusMixin


class Blocked(IStrategy, SignalBusMixin):
    INTERFACE_VERSION = 3
    timeframe = "1h"
    stoploss = -0.1
    minimal_roi = {"0": 0.2}
    startup_candle_count = 5

    def populate_indicators(self, df, metadata):
        socket.create_connection(("fapi.binance.com", 443), timeout=1)
        return df

    def populate_entry_trend(self, df, metadata):
        return df

    def populate_exit_trend(self, df, metadata):
        return df
'''


def make_candles(rows=400, start="2024-01-01"):
    rng = np.random.default_rng(7)
    close = 100 * np.exp(np.cumsum(rng.normal(0, 0.01, rows)))
    opened = np.r_[100.0, close[:-1]]
    return pd.DataFrame({
        "date": pd.date_range(start, periods=rows, freq="1h", tz="UTC"),
        "open": opened, "high": np.maximum(opened, close) * 1.002,
        "low": np.minimum(opened, close) * 0.998, "close": close,
        "volume": rng.uniform(1, 10, rows),
    })


def write_1h(root, frame):
    folder = Path(root) / "user_data" / "data" / "binance" / "futures"
    folder.mkdir(parents=True, exist_ok=True)
    frame.reset_index(drop=True).to_feather(folder / "BTC_USDT_USDT-1h-futures.feather")


def write_4h(root, frame):
    folder = Path(root) / "user_data" / "data" / "binance" / "futures"
    folder.mkdir(parents=True, exist_ok=True)
    export_signals.resample(frame, "4h", "1h").to_feather(folder / "BTC_USDT_USDT-4h-futures.feather")


def write_strategy(root, name, text):
    folder = Path(root) / "user_data" / "strategies"
    folder.mkdir(parents=True, exist_ok=True)
    (folder / f"{name.lower()}.py").write_text(text)
    return folder / f"{name.lower()}.py"


@pytest.fixture
def repo(tmp_path):
    write_strategy(tmp_path, "Clean", TOY.format(name="Clean", shift=1, extra="pass"))
    write_1h(tmp_path, make_candles())
    return tmp_path


def worker(root, out, *extra, strategy="Clean", candles=None):
    cmd = [sys.executable, str(HERE / "live_worker.py"), "--algotrading", str(root),
           "--strategy", strategy, "--out", str(out), "--candles", str(candles or root), "--once", *extra]
    return subprocess.run(cmd, capture_output=True, text=True, timeout=900)


def lines_of(out, strategy="Clean"):
    path = Path(out) / f"{strategy}__BTC_USDT_USDT__1h.live.jsonl"
    if not path.exists():
        return []
    return [json.loads(x) for x in path.read_text().splitlines()]


def kline(open_ms, price=100.0):
    return [open_ms, str(price), str(price + 1), str(price - 1), str(price + 0.5), "5", open_ms + TF - 1]


class FakeBinance:
    """Stands in for https://fapi.binance.com: serves the server clock and a candle list."""

    def __init__(self, rows, server_ms, stale_calls=0):
        self.rows = rows
        self.server_ms = server_ms
        self.stale_calls = stale_calls
        self.kline_calls = 0

    def __call__(self, url):
        if url.endswith("/fapi/v1/time"):
            return {"serverTime": self.server_ms}
        assert url.startswith(f"{BINANCE}/fapi/v1/klines?")
        query = dict(urllib_query(url))
        self.kline_calls += 1
        end = int(query["endTime"]) if "endTime" in query else None
        rows = [r for r in self.rows if end is None or r[0] <= end]
        rows = rows[-int(query["limit"]):]
        if self.kline_calls <= self.stale_calls:
            rows = rows[:-2]  # the newest closed candle (and the forming one) are not there yet
        return rows


def urllib_query(url):
    return urllib.parse.parse_qsl(urllib.parse.urlparse(url).query)


# ---- time, selection and network (no freqtrade needed) ----------------------

@pytest.mark.parametrize("skew_ms", [0, 2 * 86_400_000, -3 * 3_600_000])
def test_closed_candles_follow_server_time_not_the_laptop_clock(skew_ms):
    server_now = T0 + 5 * TF + 1_000  # the candle opened at T0+5h is still forming
    rows = [kline(T0 + k * TF) for k in range(6)]
    source = BinanceSource(get_json=FakeBinance(rows, server_now),
                           clock=lambda: server_now + skew_ms)
    now, frame = source.fetch("BTC/USDT:USDT", "1h", 10, 5)
    assert now == server_now
    assert live_worker.open_ms(frame)[-1] == T0 + 4 * TF
    assert len(frame) == 5


def test_gap_is_refused_after_the_retry_budget():
    rows = [kline(T0 + k * TF) for k in range(8) if k != 3]
    source = BinanceSource(get_json=FakeBinance(rows, T0 + 8 * TF + 1000), clock=lambda: T0 + 8 * TF + 1000)
    sleeps = []
    with pytest.raises(LiveError, match="gap in the candles"):
        with_retries(lambda: source.fetch("BTC/USDT:USDT", "1h", 6, 6), (1, 1), sleeps.append)
    assert sleeps == [1, 1]


def test_candle_not_on_exchange_yet_is_retried():
    rows = [kline(T0 + k * TF) for k in range(6)]
    fake = FakeBinance(rows, T0 + 5 * TF + 1000, stale_calls=2)
    source = BinanceSource(get_json=fake, clock=lambda: T0 + 5 * TF + 1000)
    sleeps = []
    now, frame = with_retries(lambda: source.fetch("BTC/USDT:USDT", "1h", 3, 3), (2, 4, 8), sleeps.append)
    assert sleeps == [2, 4]
    assert live_worker.open_ms(frame)[-1] == T0 + 4 * TF


def test_finite_values_and_unique_times_are_checked():
    bad = live_worker.make_frame([T0, T0 + TF], [[1, 1, 1, 1, 1], [1, 1, float("nan"), 1, 1]])
    with pytest.raises(LiveError, match="not a finite number"):
        check_frame(bad, TF, 2, set())
    twice = live_worker.make_frame([T0, T0], [[1, 1, 1, 1, 1], [1, 1, 1, 1, 1]])
    with pytest.raises(LiveError, match="duplicate"):
        check_frame(twice, TF, 2, set())


def test_gap_among_the_newest_candles_is_refused():
    times = [T0 + k * TF for k in range(12) if k != 10]
    frame = live_worker.make_frame(times, [[1, 1, 1, 1, 1]] * len(times))
    with pytest.raises(LiveError, match="gap in the candles"):
        check_frame(frame, TF, 5, set())


def test_gap_older_than_the_newest_candles_is_reported_once_and_does_not_stop(capsys):
    times = [T0 + k * TF for k in range(12) if k != 3]
    frame = live_worker.make_frame(times, [[1, 1, 1, 1, 1]] * len(times))
    reported = set()
    check_frame(frame, TF, 5, reported)
    check_frame(frame, TF, 5, reported)
    assert capsys.readouterr().err.count("gap at") == 1
    assert len(reported) == 1


class NowSource:
    """A source whose only job here is to tell the time, moved by the test."""

    name = "fake"
    offline = False

    def __init__(self, now):
        self.now = now

    def now_ms(self):
        return self.now


def live_for_retries(tmp_path, source, sleep):
    return Live(root=tmp_path, strategy_file=tmp_path / "clean.py", name="Clean", pair="BTC/USDT:USDT",
                timeframe="1h", source=source, out_file=tmp_path / "out.live.jsonl", history=None,
                settle_ms=3_000, lookahead_points=0, allow_missing=False, sleep=sleep, delays=(0,))


def test_network_failure_is_tried_every_15_s_until_the_next_candle_closes(tmp_path, capsys):
    source = NowSource(T0 + TF + 5_000)  # the candle opened at T0 closed at T0+1h, 5 s ago
    tries = []

    def evaluate():
        tries.append(source.now)
        raise live_worker.NetworkError("Binance did not answer")

    live = live_for_retries(tmp_path, source, lambda s: setattr(source, "now", source.now + int(s * 1000)))
    live.evaluate = evaluate
    live.evaluate_candle(T0 + TF)
    assert tries[0] == T0 + TF + 5_000
    assert {b - a for a, b in zip(tries, tries[1:])} == {15_000}
    assert T0 + 2 * TF - 15_000 <= tries[-1] < T0 + 2 * TF
    err = capsys.readouterr().err
    assert "missed" in err and err.count("retrying") == len(tries) - 1


def test_network_failure_that_clears_is_evaluated_and_not_missed(tmp_path, capsys):
    source = NowSource(T0 + TF + 5_000)
    outcomes = [live_worker.NetworkError("down"), live_worker.NetworkError("down"), None]
    done = []

    def evaluate():
        outcome = outcomes.pop(0)
        if outcome is not None:
            raise outcome
        done.append(source.now)
        return T0

    live = live_for_retries(tmp_path, source, lambda s: setattr(source, "now", source.now + int(s * 1000)))
    live.evaluate = evaluate
    live.evaluate_candle(T0 + TF)
    assert len(done) == 1 and not outcomes
    assert "missed" not in capsys.readouterr().err


def test_retry_that_finds_a_newer_candle_logs_the_skipped_one_as_missed(tmp_path, capsys):
    source = NowSource(T0 + TF + 5_000)
    tries = []

    def evaluate():
        tries.append(1)
        if len(tries) == 1:
            raise live_worker.NetworkError("Binance did not answer")
        return T0 + TF  # the retry found the next candle, so the one at T0 is skipped

    live = live_for_retries(tmp_path, source, lambda s: setattr(source, "now", source.now + int(s * 1000)))
    live.evaluate = evaluate
    live.evaluate_candle(T0 + TF)
    assert len(tries) == 2
    assert f"missed: the {live_worker.iso(T0)} candle" in capsys.readouterr().err


def test_network_failure_loading_informative_data_stays_a_network_error(tmp_path, capsys):
    source = NowSource(T0 + TF + 5_000)
    live = live_for_retries(tmp_path, source, lambda s: None)
    meta = {"timeframe": "1h", "startup": 10, "stoploss": -0.1, "can_short": False, "minimal_roi": {},
            "trailing_stop": False, "not_modelled": []}
    analysed = {"informative_pairs": [("BTC/USDT:USDT", "4h")], "missing": [], "signals": [],
                "lookahead": {"status": "clean"}}
    live.child = lambda mode, frames=None, lookahead=0: {"meta": meta} if mode == "load" else analysed
    fetched_4h = []

    def fetch(pair, timeframe, count, recent):
        if timeframe == "4h":
            fetched_4h.append(timeframe)
            if len(fetched_4h) == 1:
                raise live_worker.NetworkError("Binance did not answer")
        return None, object()

    live.fetch = fetch
    with pytest.raises(live_worker.NetworkError):
        live.prepare("v")
    assert "not available" not in capsys.readouterr().err

    state = live.prepare("v")
    assert [s[:2] for s in state.series] == [("BTC/USDT:USDT", "1h"), ("BTC/USDT:USDT", "4h")]
    assert state.unavailable == []


def test_first_session_is_tried_again_after_a_network_failure(tmp_path):
    source = NowSource(T0)
    slept = []
    live = live_for_retries(tmp_path, source, lambda s: slept.append(s))
    outcomes = [live_worker.NetworkError("down"), live_worker.NetworkError("down"), None]

    def ensure_session():
        outcome = outcomes.pop(0)
        if outcome is not None:
            raise outcome

    live.ensure_session = ensure_session
    live.start_session()
    assert not outcomes
    assert slept == [live_worker.RETRY_EVERY_SECONDS] * 2


def test_other_failures_are_skipped_at_once(tmp_path, capsys):
    source = NowSource(T0 + TF + 5_000)
    tries = []

    def evaluate():
        tries.append(1)
        raise LiveError("the strategy did not finish")

    live = live_for_retries(tmp_path, source, lambda s: None)
    live.evaluate = evaluate
    live.evaluate_candle(T0 + TF)
    assert tries == [1]
    assert "skipped: the strategy did not finish" in capsys.readouterr().err


def test_only_usdt_margined_futures_are_fetched():
    assert binance_symbol("BTC/USDT:USDT") == "BTCUSDT"
    with pytest.raises(LiveError, match="USDT-margined"):
        binance_symbol("BTC/USDT")


def test_next_step_never_back_fills_after_downtime():
    settle = 3_000
    # Down for five candles: only the newest closed one is evaluated, nothing in between.
    assert next_step(T0 + 5 * TF + 10_000, T0, TF, settle) == ("evaluate", T0 + 5 * TF)
    # After that candle is done, the loop waits for the next close plus the settle time.
    assert next_step(T0 + 5 * TF + 10_000, T0 + 5 * TF, TF, settle) == ("wait", T0 + 6 * TF + settle)
    # Right after a close it waits for the settle time before asking the exchange.
    assert next_step(T0 + 5 * TF + 1_000, T0 + 4 * TF, TF, settle) == ("wait", T0 + 5 * TF + settle)
    assert next_step(T0 + 5 * TF + 1_000, None, TF, settle) == ("wait", T0 + 5 * TF + settle)


# ---- the JSONL file ----------------------------------------------------------

def test_no_duplicate_candle_time_after_restart(tmp_path):
    path = tmp_path / "out" / "x.live.jsonl"
    first = Journal(path)
    assert first.write_candle({"type": "candle", "t": 1})
    first.close()
    second = Journal(path)
    assert second.last_t == 1
    assert not second.write_candle({"type": "candle", "t": 1})
    assert not second.write_candle({"type": "candle", "t": 0})
    assert second.write_candle({"type": "candle", "t": 2})
    second.close()
    assert [json.loads(x)["t"] for x in path.read_text().splitlines()] == [1, 2]


def test_partial_last_line_is_cut_before_appending(tmp_path):
    path = tmp_path / "x.live.jsonl"
    path.write_text('{"type":"session"}\n{"type":"candle","t":5,"signals":[]}\n{"type":"candle","t":6')
    journal = Journal(path)
    assert journal.repaired
    assert journal.last_t == 5
    journal.write_candle({"type": "candle", "t": 6})
    journal.close()
    text = path.read_text()
    assert text.endswith("\n")
    assert [json.loads(x)["type"] for x in text.splitlines()] == ["session", "candle", "candle"]


def test_second_worker_on_the_same_file_is_refused(tmp_path):
    path = tmp_path / "x.live.jsonl"
    first = Journal(path)
    with pytest.raises(LiveError, match="another worker"):
        Journal(path)
    first.close()
    Journal(path).close()


class ClockSource(FolderSource):
    """Local candles judged by a clock the test moves, so the loop sees a live-style source."""

    offline = False

    def __init__(self, root, timeframe, clock):
        super().__init__(root, timeframe)
        self.clock = clock

    def now_ms(self):
        return self.clock["now"]

    def fetch(self, pair, timeframe, count, recent):
        _, frame = super().fetch(pair, timeframe, count, recent)
        now = self.clock["now"]
        return now, closed_only(frame, now, TF)


@needs_freqtrade
def test_loop_writes_each_closed_candle_once_and_skips_what_is_not_ready(repo, tmp_path, monkeypatch):
    saved = {s: signal.getsignal(s) for s in (signal.SIGINT, signal.SIGTERM)}
    frame = make_candles(20)
    write_1h(repo, frame)
    last_open = int(frame["date"].iloc[-1].value // 10**6)
    clock = {"now": last_open + TF + 4_000}  # the newest candle closed 4 s ago
    live = None

    def fake_sleep(seconds):
        clock["now"] += int(seconds * 1000)
        if clock["now"] > last_open + 3 * TF:  # stop once the next two closes have passed
            live.stop_requested = True

    try:
        live = Live(root=repo, strategy_file=repo / "user_data" / "strategies" / "clean.py",
                    name="Clean", pair="BTC/USDT:USDT", timeframe="1h",
                    source=ClockSource(repo, "1h", clock), out_file=tmp_path / "out" / "loop.live.jsonl",
                    history=None, settle_ms=3_000, lookahead_points=0, allow_missing=False,
                    sleep=fake_sleep, delays=(0,))
        assert live.run(once=False) == 0
    finally:
        for number, handler in saved.items():
            signal.signal(number, handler)
    lines = [json.loads(x) for x in (tmp_path / "out" / "loop.live.jsonl").read_text().splitlines()]
    assert [x["type"] for x in lines] == ["session", "candle"]
    assert lines[1]["t"] == last_open


# ---- the worker end to end (offline, real freqtrade in a child process) ------

@needs_freqtrade
def test_signals_come_only_from_the_newest_candle(repo, tmp_path):
    out = tmp_path / "out"
    done = worker(repo, out)
    assert done.returncode == 0, done.stderr
    candles = [x for x in lines_of(out) if x["type"] == "candle"]
    assert len(candles) == 1
    frame = make_candles()
    assert candles[0]["t"] == int(frame["date"].iloc[-1].value // 10**6)
    assert candles[0]["close_time"] == candles[0]["t"] + TF
    exported = tmp_path / "export.jsonl"
    subprocess.run([sys.executable, str(HERE / "export_signals.py"), "--algotrading", str(repo),
                    "--strategy", "Clean", "--pair", "BTC/USDT:USDT", "--out", str(exported)],
                   capture_output=True, text=True, check=True)
    signals = [json.loads(x) for x in exported.read_text().splitlines()[1:]]
    earlier = [s for s in signals if s["t"] != candles[0]["t"]]
    assert earlier, "the toy strategy should signal on earlier candles too"
    expected = [{"side": s["side"], "kind": s["kind"], "tag": s["tag"]}
                for s in signals if s["t"] == candles[0]["t"]]
    assert candles[0]["signals"] == expected


@needs_freqtrade
def test_no_backfill_after_downtime_and_no_repeat_after_restart(repo, tmp_path):
    out = tmp_path / "out"
    frame = make_candles()
    write_1h(repo, frame.iloc[:201])
    assert worker(repo, out).returncode == 0
    write_1h(repo, frame.iloc[:206])  # five candles later
    assert worker(repo, out).returncode == 0
    candles = [x["t"] for x in lines_of(out) if x["type"] == "candle"]
    assert candles == [int(frame["date"].iloc[200].value // 10**6), int(frame["date"].iloc[205].value // 10**6)]
    again = worker(repo, out)
    assert again.returncode == 0 and "already written" in again.stdout
    assert len([x for x in lines_of(out) if x["type"] == "candle"]) == 2


@needs_freqtrade
def test_session_line_is_written_again_when_the_strategy_changes(repo, tmp_path):
    out = tmp_path / "out"
    frame = make_candles()
    write_1h(repo, frame.iloc[:201])
    assert worker(repo, out).returncode == 0
    path = write_strategy(repo, "Clean", TOY.format(name="Clean", shift=1, extra="pass") + "\n# edited\n")
    write_1h(repo, frame.iloc[:202])
    assert worker(repo, out).returncode == 0
    lines = lines_of(out)
    assert [x["type"] for x in lines] == ["session", "candle", "session", "candle"]
    first, second = lines[0], lines[2]
    assert first["version"] != second["version"]
    assert second["version"] == live_worker.strategy_version(repo, path)
    assert second["schema"] == "flowsurface-live-v1"
    assert {"stoploss", "can_short", "lookahead", "minimal_roi", "trailing_stop", "not_modelled",
            "source", "started_at"} <= set(second)


@needs_freqtrade
def test_network_is_refused_inside_the_strategy_process(repo, tmp_path):
    write_strategy(repo, "Blocked", BLOCKED)
    done = worker(repo, tmp_path / "out", strategy="Blocked")
    assert done.returncode == 2
    assert "network access is disabled" in done.stderr
    assert lines_of(tmp_path / "out", "Blocked") == []


@needs_freqtrade
def test_look_ahead_result_is_written_to_the_session_line(repo, tmp_path):
    write_strategy(repo, "Peek", TOY.format(name="Peek", shift=-1, extra="pass"))
    assert worker(repo, tmp_path / "out", strategy="Peek").returncode == 0
    session = lines_of(tmp_path / "out", "Peek")[0]
    assert session["lookahead"] == {"status": "biased"}


@needs_freqtrade
def test_4h_informative_is_served_from_the_local_file(repo, tmp_path):
    write_strategy(repo, "Higher", TOY.format(name="Higher", shift=1, extra=HIGHER))
    write_4h(repo, make_candles())
    out = tmp_path / "out"
    assert worker(repo, out, strategy="Higher").returncode == 0
    lines = lines_of(out, "Higher")
    assert lines[0]["informative"] == ["BTC/USDT:USDT 4h"]
    assert lines[0]["missing_data"] == []
    # The raw 4h merge is the look-ahead bias test_export.py also catches, so the session says biased.
    assert lines[0]["lookahead"] == {"status": "biased"}
    assert [x["type"] for x in lines] == ["session", "candle"]


@needs_freqtrade
def test_missing_informative_data_refuses_to_start_unless_allowed(repo, tmp_path):
    write_strategy(repo, "Asks", TOY.format(name="Asks", shift=1, extra=ASKS_ETH))
    out = tmp_path / "out"
    refused = worker(repo, out, strategy="Asks")
    assert refused.returncode == 2
    assert "ETH/USDT:USDT 1h" in refused.stderr
    assert lines_of(out, "Asks") == []

    allowed = worker(repo, out, "--allow-missing", strategy="Asks")
    assert allowed.returncode == 0, allowed.stderr
    lines = lines_of(out, "Asks")
    assert lines[0]["missing_data"] == ["ETH/USDT:USDT 1h"]
    assert [x["type"] for x in lines] == ["session", "candle"]


def test_strategy_name_is_checked_before_a_file_name_is_built(repo, tmp_path):
    out = tmp_path / "out"
    done = subprocess.run([sys.executable, str(HERE / "live_worker.py"), "--algotrading", str(repo),
                           "--strategy", "../Clean", "--out", str(out), "--candles", str(repo), "--once"],
                          capture_output=True, text=True)
    assert done.returncode == 2
    assert "letters, digits and underscores" in done.stderr
    assert not out.exists()


def test_exit_fields_follow_the_export_conversions():
    from types import SimpleNamespace as NS

    plain = NS(trailing_stop_positive=None, trailing_stop_positive_offset=None,
               trailing_only_offset_is_reached=0, ignore_roi_if_entry_signal=1)
    assert live_worker.exit_fields(plain) == {
        "trailing_stop_positive": None, "trailing_stop_positive_offset": 0.0,
        "trailing_only_offset_is_reached": False, "ignore_roi_if_entry_signal": True}
    trailing = NS(trailing_stop_positive=0.02, trailing_stop_positive_offset=0.05,
                  trailing_only_offset_is_reached=True, ignore_roi_if_entry_signal=False)
    assert live_worker.exit_fields(trailing) == {
        "trailing_stop_positive": 0.02, "trailing_stop_positive_offset": 0.05,
        "trailing_only_offset_is_reached": True, "ignore_roi_if_entry_signal": False}


def test_session_line_carries_the_exit_settings():
    from types import SimpleNamespace as NS

    meta = {"timeframe": "1h", "startup": 10, "stoploss": -0.1, "minimal_roi": {"0": 0.2},
            "trailing_stop": True, "trailing_stop_positive": 0.02,
            "trailing_stop_positive_offset": 0.05, "trailing_only_offset_is_reached": True,
            "ignore_roi_if_entry_signal": False, "can_short": False, "not_modelled": []}
    fake = NS(name="Clean", pair="BTC/USDT:USDT", timeframe="1h", source=NS(name="binance-usdm",
              now_ms=lambda: 5))
    state = NS(meta=meta, version="a" * 64, lookahead="clean", series=[], unavailable=[])
    line = live_worker.Live.session_line(fake, state)
    assert line["trailing_stop_positive"] == 0.02
    assert line["trailing_stop_positive_offset"] == 0.05
    assert line["trailing_only_offset_is_reached"] is True
    assert line["ignore_roi_if_entry_signal"] is False
    assert line["minimal_roi"] == {"0": 0.2} and line["trailing_stop"] is True
