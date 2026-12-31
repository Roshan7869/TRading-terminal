#!/usr/bin/env python3
"""Run one Freqtrade strategy on each newly closed candle and append its signals to a JSONL file.

The parent process fetches public Binance USDT-M candles (or reads local feather
files with --candles) and appends one line per closed candle to
<out>/<Strategy>__<PAIR>__<tf>.live.jsonl. The strategy runs in a child process
with network access refused, the same way export_signals.py runs it.

Paper trading only: this script never places orders and never reads API keys.
"""

import argparse
import fcntl
import hashlib
import json
import logging
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

import numpy as np
import pandas as pd

sys.path.append(str(Path(__file__).resolve().parent))
from export_signals import (  # noqa: E402
    OHLCV, CandleStore, ExportError, LocalDataProvider, Runner, block_network, check_lookahead,
    digest_path, find_strategy, load_error_reason, local_imports, sha256_file, signal_lines,
    tf_delta, unmodelled, unresolved_imports,
)

SCHEMA = "flowsurface-live-v1"
BINANCE = "https://fapi.binance.com"
NAME_PATTERN = re.compile(r"[A-Za-z0-9_]{1,80}")
RETRY_DELAYS = (2, 4, 8, 16)  # seconds before each new try at a candle that is not ready
DEFAULT_HISTORY = 1000
MAX_KLINES = 1500
CHILD_TIMEOUT = {"load": 120, "analyse": 600}
RECENT_MIN = 50  # newest candles that must have no gap, at least
RETRY_EVERY_SECONDS = 15  # between tries at a candle that failed on the network


class LiveError(Exception):
    pass


class NetworkError(LiveError):
    """Binance could not be reached or did not answer; a later try may work."""


def local_ms():
    return int(time.time() * 1000)


def timeframe_ms(timeframe):
    return int(tf_delta(timeframe) / pd.Timedelta(1, "ms"))


def iso(ms):
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).strftime("%Y-%m-%d %H:%M")


def open_ms(frame):
    return frame["date"].astype("datetime64[ms, UTC]").astype("int64").to_numpy()


def make_frame(times, values):
    """Candles as a frame with the exporter's columns, sorted by open time."""
    times = np.asarray(times, dtype="int64")
    values = np.asarray(values, dtype=float).reshape(-1, 5)
    order = np.argsort(times, kind="stable")
    frame = pd.DataFrame(values[order], columns=OHLCV[1:])
    dates = pd.to_datetime(times[order], unit="ms", utc=True).astype("datetime64[ms, UTC]")
    frame.insert(0, "date", pd.Series(dates))
    return frame


def frame_from_rows(rows):
    """Binance kline rows: [open time, open, high, low, close, volume, ...]."""
    try:
        times = [int(row[0]) for row in rows]
        values = [[float(x) for x in row[1:6]] for row in rows]
    except (IndexError, TypeError, ValueError) as error:
        raise LiveError(f"Binance sent a candle that cannot be read ({error})") from error
    return make_frame(times, values)


def check_frame(frame, step, recent, reported):
    """Refuse candles that repeat, skip a candle or hold a value that is not a number.

    Only the newest `recent` candles must be clean: an older gap or repeat is reported once
    (its open time is added to `reported`) and does not stop the worker.
    """
    times = open_ms(frame)
    steps = np.diff(times)
    irregular = np.flatnonzero(steps != step)
    first_checked = max(len(times) - recent, 0)
    for i in irregular:
        i = int(i)
        if i + 1 < first_checked:
            if int(times[i]) not in reported:
                reported.add(int(times[i]))
                print(f"warning: the candles have a gap at {iso(times[i])}, before the newest {recent}; "
                      "the worker keeps running", file=sys.stderr, flush=True)
            continue
        if steps[i] == 0:
            raise LiveError(f"duplicate candle at {iso(times[i])}")
        raise LiveError(f"gap in the candles: {iso(times[i])} is followed by {iso(times[i + 1])}, "
                        "not by the next candle")
    if not np.isfinite(frame[OHLCV[1:]].to_numpy(dtype=float)).all():
        raise LiveError("a candle has a price or volume that is not a finite number")


def newest_open(now, step):
    """Open time of the newest candle that had closed at `now`."""
    return (now // step) * step - step


def closed_only(frame, now, step):
    """Drop the candle still forming at `now`. With no clock (local files) keep every row."""
    if now is None:
        return frame
    return frame[open_ms(frame) + step <= now].reset_index(drop=True)


def binance_symbol(pair):
    base, _, rest = pair.partition("/")
    quote, _, settle = rest.partition(":")
    if not base or quote != "USDT" or settle != "USDT":
        raise LiveError(f"{pair} is not a USDT-margined futures pair such as BTC/USDT:USDT")
    return base + quote


def http_json(url):
    """GET a JSON reply with a timeout and at most two retries."""
    request = urllib.request.Request(url, headers={"User-Agent": "live-worker"})
    failure = None
    for wait in (0, 2, 4):
        time.sleep(wait)
        try:
            with urllib.request.urlopen(request, timeout=10) as reply:
                return json.loads(reply.read().decode("utf-8"))
        except (OSError, ValueError) as error:
            failure = error
    raise NetworkError(f"Binance did not answer ({type(failure).__name__}: {failure})")


class BinanceSource:
    """Public Binance USDT-M candles. Server time decides which candles are closed."""

    name = "binance-usdm"
    offline = False

    def __init__(self, get_json=None, clock=local_ms):
        self.get_json = get_json or http_json
        self.clock = clock
        self.offset = 0
        self.reported_gaps = set()

    def refresh(self):
        before = self.clock()
        server = int(self.get_json(f"{BINANCE}/fapi/v1/time")["serverTime"])
        after = self.clock()
        self.offset = server - (before + after) // 2

    def now_ms(self):
        return self.clock() + self.offset

    def klines(self, symbol, timeframe, count):
        """The newest `count` candles, paging backwards past Binance's 1500-candle limit."""
        rows, end = [], None
        while len(rows) < count:
            limit = min(MAX_KLINES, count - len(rows))
            query = {"symbol": symbol, "interval": timeframe, "limit": limit}
            if end is not None:
                query["endTime"] = end
            batch = self.get_json(f"{BINANCE}/fapi/v1/klines?{urllib.parse.urlencode(query)}")
            if not isinstance(batch, list):
                raise LiveError("Binance sent an unexpected reply to the candle request")
            if not batch:
                break
            rows = batch + rows
            end = int(batch[0][0]) - 1
            if len(batch) < limit:
                break
        return rows

    def fetch(self, pair, timeframe, count, recent):
        self.refresh()
        now = self.now_ms()
        step = timeframe_ms(timeframe)
        # One extra candle: the newest one Binance returns is usually still forming.
        frame = closed_only(frame_from_rows(self.klines(binance_symbol(pair), timeframe, count + 1)),
                            now, step).tail(count).reset_index(drop=True)
        check_frame(frame, step, recent, self.reported_gaps)
        expected = newest_open(now, step)
        if frame.empty or open_ms(frame)[-1] < expected:
            raise LiveError(f"the {iso(expected)} candle is not on Binance yet")
        return now, frame


class FolderSource:
    """Candles from a local algotrading-style tree. The newest row of each file counts as closed."""

    name = "local-candles"
    offline = True

    def __init__(self, root, timeframe):
        self.root = Path(root)
        self.store = CandleStore(self.root, timeframe)
        self.reported_gaps = set()

    def refresh(self):
        pass

    def now_ms(self):
        return local_ms()

    def fetch(self, pair, timeframe, count, recent):
        frame = self.store.get(pair, timeframe)
        if frame.empty:
            raise LiveError(f"no {timeframe} candles for {pair} under {self.root}/user_data/data")
        frame = frame.tail(count).reset_index(drop=True)
        check_frame(frame, timeframe_ms(timeframe), recent, self.reported_gaps)
        return None, frame


def with_retries(attempt, delays, sleep):
    """Run attempt(); after a LiveError wait and try again, at most len(delays) more times."""
    failure = None
    for wait in (0,) + tuple(delays):
        if wait:
            sleep(wait)
        try:
            return attempt()
        except LiveError as error:
            failure = error
    raise failure


def next_step(now, done, step, settle):
    """What the loop does next: ("wait", until_ms) or ("evaluate", close_ms of the newest candle)."""
    newest_close = (now // step) * step
    if done is not None and newest_close <= done:
        return "wait", done + step + settle
    if now < newest_close + settle:
        return "wait", newest_close + settle
    return "evaluate", newest_close


def strategy_version(root, strategy_file):
    """sha256 over the strategy file, its parameter file and the local helper modules it imports."""
    helpers = local_imports(strategy_file, [strategy_file.parent, Path(root) / "user_data" / "strategies"])
    params = strategy_file.with_suffix(".json")
    material = {
        "strategy_sha256": sha256_file(strategy_file),
        "params_sha256": sha256_file(params) if params.is_file() else None,
        "helper_sha256": {m: digest_path(p) for m, p in sorted(helpers.items())},
    }
    return hashlib.sha256(json.dumps(material, sort_keys=True).encode("utf-8")).hexdigest()


def informative_count(history, base_ms, step_ms, startup):
    """Candles of another timeframe that cover the same span as the traded history, plus warm-up."""
    return math.ceil(history * base_ms / step_ms) + startup + 3


def needed_series(found, have):
    """(pair, timeframe) pairs the strategy asked for that are not loaded yet, and unusable texts."""
    keys, unsupported = [], []
    texts = [f"{p} {t}" for p, t in found["informative_pairs"]] + found["missing"]
    for text in texts:
        parts = text.split(" ")
        if len(parts) != 2:
            unsupported.append(text)
            continue
        key = (parts[0], parts[1])
        if key not in have and key not in keys:
            keys.append(key)
    return keys, unsupported


# ---- strategy child process -------------------------------------------------

class LiveStore:
    """The candle frames the parent fetched, served to the strategy's data provider."""

    def __init__(self, frames):
        self.frames = frames
        self.missing = set()
        self.used = {}

    def get(self, pair, timeframe):
        frame = self.frames.get((pair, timeframe))
        if frame is None:
            self.missing.add(f"{pair} {timeframe}")
            return pd.DataFrame(columns=OHLCV)
        self.used[f"{pair} {timeframe}"] = {"rows": len(frame)}
        return frame


def read_frame(path):
    frame = pd.read_feather(path)[OHLCV].copy()
    frame["date"] = pd.to_datetime(frame["date"], utc=True).astype("datetime64[ms, UTC]")
    return frame.sort_values("date").reset_index(drop=True)


def load_strategy(runner):
    try:
        return runner.load()
    except ExportError:
        raise
    except Exception as error:  # noqa: BLE001 - every load failure gets a plain reason
        raise ExportError(load_error_reason(error)) from error


def exit_fields(strategy):
    """The trailing and ROI settings the live link applies, as export_signals.py writes them."""
    positive = strategy.trailing_stop_positive
    return {
        "trailing_stop_positive": None if positive is None else float(positive),
        "trailing_stop_positive_offset": float(strategy.trailing_stop_positive_offset or 0),
        "trailing_only_offset_is_reached": bool(strategy.trailing_only_offset_is_reached),
        "ignore_roi_if_entry_signal": bool(strategy.ignore_roi_if_entry_signal),
    }


def strategy_meta(strategy):
    return {
        "timeframe": strategy.timeframe,
        "startup": int(strategy.startup_candle_count or 0),
        "stoploss": float(strategy.stoploss),
        "minimal_roi": {str(k): float(v) for k, v in strategy.minimal_roi.items()},
        "trailing_stop": bool(strategy.trailing_stop),
        **exit_fields(strategy),
        "can_short": bool(strategy.can_short),
        "not_modelled": unmodelled(strategy),
    }


def informative_of(runner, store, pair, timeframe, begin, close_time, startup):
    """The informative (pair, timeframe) pairs the strategy declares, as the exporter sees them."""
    from freqtrade.enums import RunMode

    strategy = runner.load()
    strategy.dp = LocalDataProvider(store, [pair], timeframe, startup, begin, close_time, RunMode.BACKTEST)
    return [[item[0], item[1]] for item in strategy.informative_pairs()]


def run_job(job):
    """Inside the child: analyse the newest candle, or only describe the strategy."""
    block_network()
    logging.basicConfig(level=logging.ERROR)
    workdir = Path(job["workdir"])
    os.environ["SHARED_CONFIG_DIR"] = str(workdir / "no-shared-config")
    strategy_file = Path(job["strategy_file"])
    runner = Runner(job["root"], strategy_file, job["strategy"], job["pair"], job["timeframe"], workdir)
    missing = unresolved_imports(strategy_file, runner.helpers)
    if missing:
        raise ExportError("needs module " + ", ".join(missing) + ", which is neither installed in the "
                          "freqtrade environment nor a file beside the strategy or in user_data/strategies")
    strategy = load_strategy(runner)
    if job["mode"] == "load":
        return {"meta": strategy_meta(strategy)}

    frames = {(e["pair"], e["timeframe"]): read_frame(e["path"]) for e in job["frames"]}
    store = LiveStore(frames)
    pair, timeframe = job["pair"], job["timeframe"]
    traded = frames[(pair, timeframe)]
    startup = int(strategy.startup_candle_count or 0)
    begin = traded["date"].iloc[0] + startup * tf_delta(timeframe)
    close_time = traded["date"].iloc[-1] + tf_delta(timeframe)
    informative = informative_of(runner, store, pair, timeframe, begin, close_time, startup)

    full = runner.analyse(traded, store, begin, startup)
    strategy = runner.last
    # Only the newest row: earlier candles were already evaluated (or are not wanted).
    signals, _ = signal_lines(full, len(full) - 1, bool(strategy.can_short))
    lookahead = None
    if job["lookahead_points"]:
        lookahead = check_lookahead(runner, full, traded, store, begin, startup,
                                    min(startup, len(traded) - 1), job["lookahead_points"])
    return {
        "meta": strategy_meta(strategy),
        "signals": [{"side": s["side"], "kind": s["kind"], "tag": s["tag"]} for s in signals],
        "informative_pairs": informative,
        "missing": sorted(store.missing),
        "lookahead": lookahead,
    }


def plain_error(error):
    if isinstance(error, ExportError):
        return str(error)
    return f"{type(error).__name__}: {error}"[:300]


def child_main(job_file):
    job = json.loads(Path(job_file).read_text(encoding="utf-8"))
    try:
        result = {"ok": True, **run_job(job)}
    except Exception as error:  # noqa: BLE001 - the parent shows this reason
        result = {"ok": False, "error": plain_error(error)}
    Path(job["result"]).write_text(json.dumps(result, default=str), encoding="utf-8")
    return 0


def run_child(fields, frames, timeout):
    """Run the strategy in a child process on the given frames; returns its result."""
    workdir = Path(tempfile.mkdtemp(prefix="live-run-"))
    try:
        (workdir / "frames").mkdir()
        entries = []
        for number, ((pair, timeframe), frame) in enumerate(frames.items()):
            path = workdir / "frames" / f"{number}.feather"
            frame.to_feather(path)
            entries.append({"pair": pair, "timeframe": timeframe, "path": str(path)})
        job = {**fields, "workdir": str(workdir), "frames": entries, "result": str(workdir / "result.json")}
        job_file = workdir / "job.json"
        job_file.write_text(json.dumps(job), encoding="utf-8")
        try:
            done = subprocess.run(
                [sys.executable, "-I", str(Path(__file__).resolve()), "--child", str(job_file)],
                capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired as error:
            raise LiveError(f"the strategy did not finish within {timeout} s") from error
        result_file = workdir / "result.json"
        if not result_file.is_file():
            last = (done.stderr.strip().splitlines() or ["no output"])[-1]
            raise LiveError(f"the strategy run stopped: {last[:300]}")
        result = json.loads(result_file.read_text(encoding="utf-8"))
        if not result["ok"]:
            raise LiveError(result["error"])
        return result
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


# ---- the JSONL file ----------------------------------------------------------

class Journal:
    """The output file: one writer at a time, append-only, never a candle time twice."""

    def __init__(self, path):
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.lock = open(self.path.with_name(self.path.name + ".lock"), "a", encoding="utf-8")
        try:
            fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            self.lock.close()
            raise LiveError(f"another worker is already writing {self.path.name}") from error
        self.repaired = self.repair_tail()
        self.last_t = self.read_last_t()

    def close(self):
        self.lock.close()

    def repair_tail(self):
        """Cut a last line that was not finished (no newline yet) so the next line starts clean."""
        if not self.path.is_file():
            return False
        data = self.path.read_bytes()
        if data and not data.endswith(b"\n"):
            os.truncate(self.path, data.rfind(b"\n") + 1)
            return True
        return False

    TAIL_CHUNK_BYTES = 65_536
    TAIL_MAX_BYTES = 1_048_576

    def read_last_t(self):
        if not self.path.is_file():
            return None
        with open(self.path, "rb") as fh:
            pos = fh.seek(0, os.SEEK_END)
            scanned = 0
            carry = b""
            while pos > 0 and scanned < self.TAIL_MAX_BYTES:
                read_len = min(self.TAIL_CHUNK_BYTES, pos, self.TAIL_MAX_BYTES - scanned)
                pos -= read_len
                scanned += read_len
                fh.seek(pos)
                data = fh.read(read_len) + carry
                if pos > 0:
                    nl = data.find(b"\n")
                    if nl == -1:
                        carry = data
                        continue
                    carry = data[:nl]
                    lines = data[nl + 1:].splitlines()
                else:
                    carry = b""
                    lines = data.splitlines()
                for line in reversed(lines):
                    try:
                        item = json.loads(line)
                    except ValueError:
                        continue
                    if isinstance(item, dict) and item.get("type") == "candle":
                        try:
                            return int(item["t"])
                        except (KeyError, TypeError, ValueError):
                            continue
        return None

    def append(self, item):
        data = (json.dumps(item, allow_nan=False) + "\n").encode("utf-8")
        fd = os.open(self.path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o644)
        try:
            view = memoryview(data)
            while view:
                view = view[os.write(fd, view):]
            os.fsync(fd)
        finally:
            os.close(fd)

    def write_candle(self, candle):
        if self.last_t is not None and candle["t"] <= self.last_t:
            return False
        self.append(candle)
        self.last_t = candle["t"]
        return True


# ---- the worker --------------------------------------------------------------

@dataclass
class State:
    version: str
    meta: dict
    lookahead: str
    series: list       # (pair, timeframe, count) fetched for each candle; the traded one first
    unavailable: list  # "pair timeframe" texts the strategy wants but cannot be loaded


class Live:
    def __init__(self, *, root, strategy_file, name, pair, timeframe, source, out_file, history,
                 settle_ms, lookahead_points, allow_missing, sleep=time.sleep, delays=RETRY_DELAYS):
        self.root = root
        self.strategy_file = strategy_file
        self.name = name
        self.pair = pair
        self.timeframe = timeframe
        self.step_ms = timeframe_ms(timeframe)
        self.source = source
        self.history = history
        self.settle_ms = settle_ms
        self.lookahead_points = lookahead_points
        self.allow_missing = allow_missing
        self.sleep = sleep
        self.delays = delays
        self.journal = Journal(out_file)
        if self.journal.repaired:
            print("repaired: removed an unfinished last line", file=sys.stderr, flush=True)
        self.state = None
        self.stop_requested = False

    # helpers

    def version_now(self):
        return strategy_version(self.root, self.strategy_file)

    def child(self, mode, frames=None, lookahead=0):
        fields = {"mode": mode, "root": str(self.root), "strategy_file": str(self.strategy_file),
                  "strategy": self.name, "pair": self.pair, "timeframe": self.timeframe,
                  "lookahead_points": lookahead}
        return run_child(fields, frames or {}, CHILD_TIMEOUT[mode])

    def fetch(self, pair, timeframe, count, recent):
        return with_retries(lambda: self.source.fetch(pair, timeframe, count, recent), self.delays, self.sleep)

    def recent_checked(self, meta):
        """Newest candles that must have no gap: the warm-up of the strategy, at least RECENT_MIN."""
        return max(RECENT_MIN, meta["startup"])

    def refresh(self):
        try:
            self.source.refresh()
        except Exception as error:  # noqa: BLE001 - keep the last clock offset rather than stop
            print(f"warning: clock check failed, keeping the last one: {error}", file=sys.stderr, flush=True)

    def refuse_or_warn(self, reason):
        if not self.allow_missing:
            raise LiveError(f"{reason}; refusing to run (pass --allow-missing to run anyway)")
        print(f"warning: {reason}; running anyway with --allow-missing", file=sys.stderr, flush=True)

    def sleep_until(self, target):
        while not self.stop_requested:
            remaining = target - self.source.now_ms()
            if remaining <= 0:
                return
            self.sleep(min(remaining / 1000, 1.0))

    def safely(self, step):
        try:
            step()
            return True
        except Exception as error:  # noqa: BLE001 - one bad candle must not stop the worker
            self.skipped(error)
        return False

    def skipped(self, error):
        if isinstance(error, LiveError):
            print(f"skipped: {error}; nothing written for this candle", file=sys.stderr, flush=True)
        else:
            print(f"skipped: unexpected {type(error).__name__}: {error}; nothing written for this candle",
                  file=sys.stderr, flush=True)

    def start_session(self):
        """The first session of a running worker. A network failure is tried again every
        RETRY_EVERY_SECONDS until it clears or the worker is stopped."""
        while True:
            try:
                self.ensure_session()
                return
            except NetworkError as error:
                if self.stop_requested:
                    raise
                print(f"retrying the strategy session in {RETRY_EVERY_SECONDS} s ({error})",
                      file=sys.stderr, flush=True)
                self.sleep(RETRY_EVERY_SECONDS)

    def evaluate_candle(self, close_ms):
        """Evaluate the candle that closed at `close_ms`. A network failure is tried again every
        RETRY_EVERY_SECONDS until the next candle closes; then the candle is logged as missed."""
        while True:
            try:
                opened = self.evaluate()
                expected = close_ms - self.step_ms
                if opened > expected:
                    print(f"missed: the {iso(expected)} candle could not be evaluated in time; "
                          "nothing written for it", file=sys.stderr, flush=True)
                return
            except NetworkError as error:
                last_try = self.source.now_ms() + RETRY_EVERY_SECONDS * 1000
                if self.stop_requested or last_try >= close_ms + self.step_ms:
                    print(f"missed: the {iso(close_ms - self.step_ms)} candle could not be evaluated ({error}); "
                          "nothing written for it", file=sys.stderr, flush=True)
                    return
                print(f"retrying the {iso(close_ms - self.step_ms)} candle in {RETRY_EVERY_SECONDS} s ({error})",
                      file=sys.stderr, flush=True)
                self.sleep(RETRY_EVERY_SECONDS)
            except Exception as error:  # noqa: BLE001 - one bad candle must not stop the worker
                self.skipped(error)
                return

    # session and candles

    def prepare(self, version):
        """Load the strategy, find the data it needs, and check it for look-ahead."""
        meta = self.child("load")["meta"]
        if meta["timeframe"] != self.timeframe:
            raise LiveError(f"{self.name} is written for {meta['timeframe']}, not {self.timeframe}")
        history = self.history or max(DEFAULT_HISTORY, 4 * meta["startup"])
        if history <= meta["startup"]:
            raise LiveError(f"--history must be more than the strategy's startup_candle_count ({meta['startup']})")
        recent = self.recent_checked(meta)
        frames = {(self.pair, self.timeframe): self.fetch(self.pair, self.timeframe, history, recent)[1]}
        series, unavailable = [(self.pair, self.timeframe, history)], []

        found = self.child("analyse", frames)
        keys, unsupported = needed_series(found, set(frames))
        for text in unsupported:
            self.refuse_or_warn(f"the strategy asks for {text}, which this worker cannot fetch")
            unavailable.append(text)
        base_ms = timeframe_ms(self.timeframe)
        for pair, timeframe in keys:
            count = informative_count(history, base_ms, timeframe_ms(timeframe), meta["startup"])
            try:
                frames[(pair, timeframe)] = self.fetch(pair, timeframe, count, recent)[1]
                series.append((pair, timeframe, count))
            except NetworkError:
                raise  # not a missing series: the session is tried again
            except LiveError as error:
                unavailable.append(f"{pair} {timeframe}")
                self.refuse_or_warn(f"{pair} {timeframe} is not available ({error})")

        final = self.child("analyse", frames, self.lookahead_points)
        for text in final["missing"]:
            if text not in unavailable:
                unavailable.append(text)
                self.refuse_or_warn(f"the strategy asks for {text}, which was not loaded")
        status = (final["lookahead"] or {}).get("status", "unchecked")
        return State(version, meta, status, series, unavailable)

    def session_line(self, state):
        meta = state.meta
        return {
            "type": "session", "schema": SCHEMA, "strategy": self.name, "version": state.version,
            "pair": self.pair, "timeframe": self.timeframe, "stoploss": meta["stoploss"],
            "can_short": meta["can_short"], "lookahead": {"status": state.lookahead},
            "minimal_roi": meta["minimal_roi"], "trailing_stop": meta["trailing_stop"],
            "trailing_stop_positive": meta["trailing_stop_positive"],
            "trailing_stop_positive_offset": meta["trailing_stop_positive_offset"],
            "trailing_only_offset_is_reached": meta["trailing_only_offset_is_reached"],
            "ignore_roi_if_entry_signal": meta["ignore_roi_if_entry_signal"],
            "not_modelled": meta["not_modelled"], "source": self.source.name,
            "started_at": int(self.source.now_ms()),
            "informative": [f"{p} {t}" for p, t, _ in state.series[1:]],
            "missing_data": state.unavailable,
        }

    def ensure_session(self):
        """Write a session line when there is none yet or the strategy files changed."""
        version = self.version_now()
        if self.state is not None and version == self.state.version:
            return
        state = self.prepare(version)
        self.journal.append(self.session_line(state))
        self.state = state
        informative = ", ".join(f"{p} {t}" for p, t, _ in state.series[1:]) or "none"
        print(f"session {version[:12]}: look-ahead {state.lookahead}, informative {informative}, "
              f"missing {', '.join(state.unavailable) or 'none'}", flush=True)

    def evaluate(self):
        """Evaluate the newest closed candle and append its line. Returns that candle's open time."""
        self.ensure_session()
        state = self.state
        recent = self.recent_checked(state.meta)
        frames = {(p, t): self.fetch(p, t, count, recent)[1] for p, t, count in state.series}
        traded = frames[(self.pair, self.timeframe)]
        opened = int(open_ms(traded)[-1])
        if self.journal.last_t is not None and opened <= self.journal.last_t:
            print(f"{iso(opened)} already written, nothing to do", flush=True)
            return opened
        found = self.child("analyse", frames)
        if self.version_now() != state.version:
            raise LiveError("the strategy files changed during this candle; the new version starts with the next one")
        new = [t for t in found["missing"] if t not in state.unavailable]
        if new:
            if not self.allow_missing:
                raise LiveError(f"the strategy asked for {', '.join(new)}, which was not loaded")
            state.unavailable.extend(new)
            self.journal.append(self.session_line(state))
            print(f"warning: the strategy asked for {', '.join(new)}, which was not loaded; "
                  "updated session missing_data", file=sys.stderr, flush=True)
        candle = {"type": "candle", "t": opened, "close_time": opened + self.step_ms,
                  "evaluated_at": int(self.source.now_ms()), "close": float(traded["close"].iloc[-1]),
                  "signals": found["signals"]}
        written = self.journal.write_candle(candle)
        print(f"{iso(opened)} close {candle['close']} signals {len(found['signals'])} "
              f"{'written' if written else 'not written (time not newer than the file)'}", flush=True)
        return opened

    def install_signal_handlers(self):
        def request_stop(_signum, _frame):
            self.stop_requested = True
            print("stop requested; finishing the current step", file=sys.stderr, flush=True)

        signal.signal(signal.SIGINT, request_stop)
        signal.signal(signal.SIGTERM, request_stop)

    def run(self, once):
        try:
            if once:
                self.ensure_session()  # refuses to start when the strategy cannot run safely
            else:
                self.start_session()
            if once or self.source.offline:
                self.refresh()
                if not self.source.offline:
                    newest = (self.source.now_ms() // self.step_ms) * self.step_ms
                    self.sleep_until(newest + self.settle_ms)
                return 0 if self.safely(self.evaluate) else 1
            self.install_signal_handlers()
            done = None if self.journal.last_t is None else self.journal.last_t + self.step_ms
            while not self.stop_requested:
                self.refresh()
                action, when = next_step(self.source.now_ms(), done, self.step_ms, self.settle_ms)
                if action == "wait":
                    self.sleep_until(when)
                    continue
                self.evaluate_candle(when)
                done = when
            print("stopped", flush=True)
            return 0
        finally:
            self.journal.close()


def build_live(args):
    root = Path(args.algotrading).resolve()
    if not NAME_PATTERN.fullmatch(args.strategy):
        raise LiveError("strategy names use only letters, digits and underscores")
    strategy_file, info = find_strategy(root, args.strategy, args.include_generated,
                                        args.include_archived, args.strategy_file)
    timeframe = args.timeframe or info["timeframe"]
    if not timeframe:
        raise LiveError(f"{args.strategy} does not name a timeframe; pass --timeframe")
    timeframe_ms(timeframe)
    if info["timeframe"] and timeframe != info["timeframe"]:
        print(f"warning: {args.strategy} is written for {info['timeframe']}; running it on {timeframe}",
              file=sys.stderr)
    if args.candles:
        source = FolderSource(args.candles, timeframe)
    else:
        binance_symbol(args.pair)
        source = BinanceSource()
    stem = args.pair.replace("/", "_").replace(":", "_")
    return Live(root=root, strategy_file=strategy_file, name=args.strategy, pair=args.pair,
                timeframe=timeframe, source=source,
                out_file=Path(args.out) / f"{args.strategy}__{stem}__{timeframe}.live.jsonl",
                history=args.history, settle_ms=int(args.settle_seconds * 1000),
                lookahead_points=args.lookahead_points, allow_missing=args.allow_missing)


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--algotrading", required=True, help="path of the algotrading checkout")
    parser.add_argument("--strategy", required=True, help="strategy class name")
    parser.add_argument("--strategy-file", help="file relative to user_data/strategies")
    parser.add_argument("--pair", default="BTC/USDT:USDT")
    parser.add_argument("--timeframe", help="defaults to the strategy's own")
    parser.add_argument("--out", required=True, help="folder for the .live.jsonl file")
    parser.add_argument("--history", type=int, help="candles to load (default max(1000, 4 x startup))")
    parser.add_argument("--settle-seconds", type=float, default=3,
                        help="wait after a candle closes before asking for it")
    parser.add_argument("--once", action="store_true", help="evaluate the newest closed candle and exit")
    parser.add_argument("--candles", help="offline: read feather candles from this algotrading-style tree")
    parser.add_argument("--lookahead-points", type=int, default=25)
    parser.add_argument("--allow-missing", action="store_true",
                        help="run even when a candle set the strategy asks for cannot be loaded")
    parser.add_argument("--include-generated", action="store_true")
    parser.add_argument("--include-archived", action="store_true")
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        return build_live(args).run(once=args.once)
    except (LiveError, ExportError) as error:
        print(f"error: {error}", file=sys.stderr, flush=True)
        return 2


if __name__ == "__main__":
    if sys.argv[1:2] == ["--child"]:
        sys.exit(child_main(sys.argv[2]))
    sys.exit(main())
