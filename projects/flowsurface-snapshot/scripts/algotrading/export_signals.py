#!/usr/bin/env python3
"""Export one Freqtrade strategy's entry/exit signals to JSONL, with a look-ahead check.

The strategy runs on local feather candles through the installed freqtrade
package. Only the strategy file and the local modules it imports are copied to a
temporary folder and run there; the shared signal bus is replaced by neutral
values and network connections are refused.

This runs the strategy's Python code. It is not a sandbox against hostile code.
"""

import argparse
import ast
import hashlib
import json
import logging
import math
import os
import shutil
import socket
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

import numpy as np
import pandas as pd

sys.path.append(str(Path(__file__).resolve().parent))
from list_strategies import catalogue  # noqa: E402

SCHEMA = "flowsurface-signals-v1"
NEUTRAL_SIGNALS = {"ta_rating": "Hold", "sentiment_score": 0.0, "breaker_state": "HEALTHY"}

SIGNAL_BUS_STUB = f'''
NEUTRAL = {NEUTRAL_SIGNALS!r}

class SignalBusMixin:
    """Neutral replacement written by the flowsurface exporter."""
    def publish_signal(self, *a, **k): pass
    def get_signal(self, *a, **k): return None
    def has_signal(self, *a, **k): return False
    def _load_signals(self): return dict(NEUTRAL)
'''

# (side, kind, column)
SIGNAL_COLUMNS = (
    ("long", "entry", "enter_long"), ("short", "entry", "enter_short"),
    ("long", "exit", "exit_long"), ("short", "exit", "exit_short"),
)
OHLCV = ["date", "open", "high", "low", "close", "volume"]
CALLBACKS = (
    "custom_stoploss", "custom_exit", "custom_roi", "custom_stake_amount", "leverage",
    "custom_entry_price", "custom_exit_price", "confirm_trade_entry", "confirm_trade_exit",
    "adjust_trade_position", "check_entry_timeout", "check_exit_timeout", "order_filled",
    "adjust_entry_price", "adjust_order_price",
)


class ExportError(Exception):
    pass


def block_network():
    def refuse(*_a, **_k):
        raise ConnectionRefusedError("network access is disabled in the signal exporter")

    socket.socket.connect = refuse
    socket.socket.connect_ex = refuse
    socket.create_connection = refuse
    socket.getaddrinfo = refuse


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


_DIGESTS = {}


def digest_path(path):
    """sha256 of a file, or of a package folder's files (names and contents)."""
    path = Path(path)
    if not path.is_dir():
        return sha256_file(path)
    digest = hashlib.sha256()
    for item in sorted(p for p in path.rglob("*") if p.is_file() and "__pycache__" not in p.parts):
        digest.update(item.relative_to(path).as_posix().encode())
        digest.update(bytes.fromhex(digest_path(item)))
    return digest.hexdigest()


def cached_digest(path):
    """digest_path, remembered per file version so that a batch hashes each file once."""
    stat = Path(path).stat()
    key = (str(path), stat.st_mtime_ns, stat.st_size)
    if key not in _DIGESTS:
        _DIGESTS[key] = digest_path(path)
    return _DIGESTS[key]


def candle_files(root, pair):
    """Every local candle file of a pair, whatever its timeframe."""
    stem = pair.replace("/", "_").replace(":", "_")
    data = Path(root) / "user_data" / "data"
    found = []
    for folder in (data / "binance", data):
        if folder.is_dir():
            found += sorted(folder.glob(f"{stem}-*.feather"))
            found += sorted((folder / "futures").glob(f"{stem}-*-futures.feather"))
    return sorted(set(found))


def canonical_variant(variant):
    """The one text form of a parameter variant, used for hashes and file names."""
    return json.dumps(variant, sort_keys=True, separators=(",", ":"), allow_nan=False)


def variant_key(variant):
    return hashlib.sha256(canonical_variant(variant).encode()).hexdigest()[:10]


def fingerprint(root, strategy_file, name, pair, timeframe, timerange, lookahead_points,
                variant=None):
    """Hash of everything that decides an export's result, computed without running it.

    The batch runner compares this with the fingerprint stored in an existing
    output to decide whether that output is still up to date.
    """
    root = Path(root)
    strategy_file = Path(strategy_file)
    params = strategy_file.with_suffix(".json")
    helpers = local_imports(strategy_file, [strategy_file.parent, root / "user_data" / "strategies"])
    try:
        from importlib.metadata import version
        freqtrade_version = version("freqtrade")
    except Exception:  # noqa: BLE001 - not installed: the export would fail anyway
        freqtrade_version = None
    material = {
        "schema": SCHEMA,
        "exporter": sha256_file(Path(__file__).resolve()),
        "strategy": name,
        "strategy_sha256": sha256_file(strategy_file),
        "params_sha256": sha256_file(params) if params.is_file() else None,
        "helper_sha256": {m: cached_digest(p) for m, p in sorted(helpers.items())},
        "candle_sha256": {p.name: cached_digest(p) for p in candle_files(root, pair)},
        "pair": pair,
        "timeframe": timeframe,
        "timerange": timerange or "",
        "lookahead_points": int(lookahead_points),
        "freqtrade_version": freqtrade_version,
    }
    if variant:
        material["variant"] = variant
    text = json.dumps(material, sort_keys=True)
    return hashlib.sha256(text.encode()).hexdigest()


def inputs_unchanged(root, header):
    """Whether the other candles an export read (or missed) are still the same.

    `fingerprint` only knows the traded pair; which other pairs a strategy asks
    for is known after it ran.
    """
    store = CandleStore(root, header["timeframe"])
    for key, entry in header.get("informative", {}).items():
        path = store._file(*key.rsplit(" ", 1))
        if "sha256" in entry:
            if path is None or cached_digest(path) != entry["sha256"]:
                return False
        elif path is not None and "reason" not in entry:
            return False
    for key in header.get("missing_data", []):
        parts = key.split(" ")
        if len(parts) == 2 and not store.get(*parts).empty:
            return False
    return True


def git_revision(root):
    try:
        rev = subprocess.run(["git", "-C", str(root), "rev-parse", "HEAD"],
                             capture_output=True, text=True, check=True).stdout.strip()
        dirty = subprocess.run(
            ["git", "-C", str(root), "status", "--porcelain", "--", "user_data/strategies"],
            capture_output=True, text=True, check=True).stdout.strip()
        return rev + ("-dirty" if dirty else "")
    except (OSError, subprocess.CalledProcessError):
        return "unknown"


def tf_delta(timeframe):
    units = {"m": "min", "h": "h", "d": "D"}
    if len(timeframe) < 2 or timeframe[-1] not in units or not timeframe[:-1].isdigit():
        raise ExportError(f"unsupported timeframe {timeframe!r}")
    return pd.Timedelta(int(timeframe[:-1]), units[timeframe[-1]])


class CandleStore:
    """Local feather candles, with higher timeframes resampled from the base one."""

    def __init__(self, root, base_timeframe):
        data = Path(root) / "user_data" / "data"
        self.dirs = [data / "binance", data]
        self.base_timeframe = base_timeframe
        self.cache = {}
        self.used = {}
        self.missing = set()

    def _file(self, pair, timeframe):
        stem = pair.replace("/", "_").replace(":", "_")
        for folder in self.dirs:
            if ":" in pair:
                path = folder / "futures" / f"{stem}-{timeframe}-futures.feather"
            else:
                path = folder / f"{stem}-{timeframe}.feather"
            if path.is_file():
                return path
        return None

    def _read(self, path, pair, timeframe):
        frame = pd.read_feather(path)[OHLCV].copy()
        frame["date"] = pd.to_datetime(frame["date"], utc=True).astype("datetime64[ms, UTC]")
        frame = frame.sort_values("date").drop_duplicates("date").reset_index(drop=True)
        self.used[f"{pair} {timeframe}"] = {"file": path.name, "sha256": sha256_file(path)}
        return frame

    def get(self, pair, timeframe):
        key = (pair, timeframe)
        if key not in self.cache:
            path = self._file(pair, timeframe)
            if path is None:
                self.cache[key] = self._resample(pair, timeframe)
            else:
                frame = self._read(path, pair, timeframe)
                self.cache[key] = self._prefer_full_coverage(frame, pair, timeframe)
            if self.cache[key].empty:
                self.missing.add(f"{pair} {timeframe}")
        return self.cache[key]

    def _prefer_full_coverage(self, frame, pair, timeframe):
        """Resample instead when a higher-timeframe file misses part of the base range.

        A partial file leaves indicators empty (or triggers strategy fallbacks)
        outside its range without any error.
        """
        base = self.base_timeframe
        if tf_delta(timeframe) <= tf_delta(base) or self._file(pair, base) is None:
            return frame
        candles = self.get(pair, base)
        slack = 2 * tf_delta(timeframe)
        if (len(frame) and frame["date"].iloc[0] <= candles["date"].iloc[0] + slack
                and frame["date"].iloc[-1] + slack >= candles["date"].iloc[-1]):
            return frame
        resampled = self._resample(pair, timeframe)
        if len(resampled) <= len(frame):
            return frame
        covered = (f"{frame['date'].iloc[0]:%Y-%m-%d}..{frame['date'].iloc[-1]:%Y-%m-%d}"
                   if len(frame) else "nothing")
        self.used[f"{pair} {timeframe}"] = {"resampled_from": base,
                                            "reason": f"file covers only {covered}"}
        return resampled

    def _resample(self, pair, timeframe):
        base = self.base_timeframe
        step, base_step = tf_delta(timeframe), tf_delta(base)
        if step <= base_step or step % base_step or step > pd.Timedelta("1D"):
            return pd.DataFrame(columns=OHLCV)
        if self._file(pair, base) is None:
            return pd.DataFrame(columns=OHLCV)
        frame = resample(self.get(pair, base), timeframe, base)
        self.used[f"{pair} {timeframe}"] = {"resampled_from": base}
        return frame


def resample(base, timeframe, base_timeframe):
    """Aggregate to a higher timeframe, keeping only buckets that have closed."""
    if base.empty:
        return base
    step, base_step = tf_delta(timeframe), tf_delta(base_timeframe)
    agg = {"open": "first", "high": "max", "low": "min", "close": "last", "volume": "sum"}
    out = (base.set_index("date").resample(step, origin="epoch", label="left", closed="left")
           .agg(agg).dropna(subset=["open"]).reset_index())
    out = out[out["date"] + step <= base["date"].iloc[-1] + base_step]
    return out.reset_index(drop=True)


class LocalDataProvider:
    """The subset of freqtrade's DataProvider that indicator code uses.

    `begin` and `close_time` bound what is visible: a candle is returned only if
    it had closed by `close_time`.
    """

    def __init__(self, store, whitelist, timeframe, startup, begin, close_time, runmode):
        self.store = store
        self.whitelist = list(whitelist)
        self.timeframe = timeframe
        self.startup = startup
        self.begin = begin
        self.close_time = close_time
        self.runmode = runmode
        self.analyzed = {}

    def current_whitelist(self):
        return list(self.whitelist)

    def get_pair_dataframe(self, pair, timeframe=None, candle_type=""):
        timeframe = timeframe or self.timeframe
        if str(candle_type) not in ("", "spot", "futures"):
            self.store.missing.add(f"{pair} {timeframe} {candle_type}")
            return pd.DataFrame(columns=OHLCV)
        frame = self.store.get(pair, timeframe)
        if frame.empty:
            return frame.copy()
        step = tf_delta(timeframe)
        keep = ((frame["date"] >= self.begin - self.startup * step)
                & (frame["date"] + step <= self.close_time))
        return frame.loc[keep].reset_index(drop=True).copy()

    historic_ohlcv = get_pair_dataframe
    ohlcv = get_pair_dataframe

    def get_analyzed_dataframe(self, pair, timeframe):
        frame = self.analyzed.get(pair, pd.DataFrame(columns=OHLCV))
        date = frame["date"].iloc[-1] if len(frame) else datetime.fromtimestamp(0, timezone.utc)
        return frame, date


def local_imports(source_file, search_dirs):
    """Local modules and packages the strategy imports, transitively.

    Returns {top_level_name: path}. The path is a .py file, or a package folder
    (one with __init__.py) that is copied whole. `signal_bus_mixin` is left out
    because the exporter supplies its own neutral version.
    """
    found, queue = {}, [source_file]
    while queue:
        path = queue.pop()
        tree = ast.parse(path.read_text(encoding="utf-8", errors="replace"), filename=str(path))
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                names = [a.name for a in node.names]
            elif isinstance(node, ast.ImportFrom) and node.module and not node.level:
                names = [node.module]
            else:
                continue
            for name in names:
                top = name.split(".")[0]
                if top in found or top == "signal_bus_mixin":
                    continue
                for folder in search_dirs:
                    candidate = folder / f"{top}.py"
                    package = folder / top
                    if candidate.is_file():
                        found[top] = candidate
                        queue.append(candidate)
                        break
                    if (package / "__init__.py").is_file():
                        found[top] = package
                        queue.extend(sorted(package.rglob("*.py")))
                        break
    return found


def copy_helpers(helpers, stage):
    for module, path in helpers.items():
        if path.is_dir():
            shutil.copytree(path, stage / module,
                            ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
        else:
            shutil.copy(path, stage / f"{module}.py")


def unresolved_imports(source_file, helpers):
    """Top-level imports that neither the freqtrade environment nor the copied helpers provide.

    Freqtrade hides the name of a missing module inside its own error, so the check is
    made here, before the strategy is loaded.
    """
    import importlib.util

    tree = ast.parse(source_file.read_text(encoding="utf-8", errors="replace"))
    missing = []
    for node in tree.body:
        if isinstance(node, ast.Import):
            names = [a.name for a in node.names]
        elif isinstance(node, ast.ImportFrom) and node.module and not node.level:
            names = [node.module]
        else:
            continue
        for name in names:
            top = name.split(".")[0]
            if top in helpers or top == "signal_bus_mixin" or top in missing:
                continue
            try:
                available = importlib.util.find_spec(top) is not None
            except (ImportError, ValueError):
                available = False
            if not available:
                missing.append(top)
    return missing


def load_error_reason(error):
    """A plain reason for a strategy that will not import or load."""
    if isinstance(error, ModuleNotFoundError) and error.name:
        top = error.name.split(".")[0]
        return (f"needs module {top}, which is neither installed in the freqtrade "
                f"environment nor a file beside the strategy or in user_data/strategies")
    return f"strategy failed to load: {type(error).__name__}: {error}"


def find_strategy(root, name, include_generated=False, include_archived=False, file=None):
    base = Path(root) / "user_data" / "strategies"
    matches = [s for s in catalogue(root) if s["name"] == name]
    if file:
        matches = [s for s in matches if s["file"] == file]
    else:
        matches = [s for s in matches
                   if (include_generated or not s["generated"])
                   and (include_archived or not s["archived"])]
    if not matches:
        raise ExportError(f"strategy {name} not found (archived and generated ones need "
                          "--include-archived / --include-generated)")
    top = [s for s in matches if "/" not in s["file"]]
    matches = top or matches
    if len(matches) > 1:
        files = ", ".join(s["file"] for s in matches)
        raise ExportError(f"{name} is defined in several files, pick one with --strategy-file: {files}")
    return base / matches[0]["file"], matches[0]


MAX_VARIANT_BYTES = 1 << 16
SPECIAL_OVERRIDES = {
    "stoploss": "a number from -1 up to, but not including, 0",
    "trailing_stop_positive": "a number above 0 and below 1",
}
PARAM_KINDS = {"IntParameter": "int", "DecimalParameter": "decimal", "RealParameter": "real",
               "BooleanParameter": "bool", "CategoricalParameter": "categorical"}
NUMERIC_KINDS = ("int", "decimal", "real")


def parse_overrides(set_items, variant_file):
    """Raw {name: value} from --variant-file and --set NAME=JSON, each name given once."""
    overrides = {}
    if variant_file:
        path = Path(variant_file)
        try:
            if path.stat().st_size > MAX_VARIANT_BYTES:
                raise ExportError("--variant-file is larger than 64 KB")
            data = json.loads(path.read_text(encoding="utf-8"))
        except OSError as error:
            raise ExportError(f"cannot read --variant-file: {error.strerror or error}") from error
        except ValueError as error:
            raise ExportError("--variant-file must hold one JSON object") from error
        if not isinstance(data, dict):
            raise ExportError("--variant-file must hold one JSON object")
        overrides.update(data)
    for item in set_items or []:
        name, sep, text = item.partition("=")
        if not sep or not name.strip():
            raise ExportError(f"--set must look like NAME=VALUE, for example --set ema_fast=7 "
                              f"(got {item!r})")
        if name in overrides:
            raise ExportError(f"{name} is set more than once")
        try:
            overrides[name] = json.loads(text, parse_constant=_reject_constant)
        except ValueError as error:
            raise ExportError(f"--set {name}: the value must be JSON, such as 7, 0.5, true or "
                              f'"text"') from error
    return overrides


def _reject_constant(text):
    raise ValueError(f"{text} is not a usable value")


def kind_of(param):
    for cls in type(param).__mro__:
        if cls.__name__ in PARAM_KINDS:
            return PARAM_KINDS[cls.__name__]
    return "other"


def parameter_spec(strategy, name, param):
    """What the terminal needs to offer a parameter: its type, range and options."""
    kind = kind_of(param)
    spec = {"type": kind, "space": param.space,
            "default": getattr(getattr(type(strategy), name, None), "value", None)}
    if kind in NUMERIC_KINDS:
        spec.update(low=param.low, high=param.high)
    if kind == "decimal":
        spec["decimals"] = param.decimals
    if kind == "categorical":
        spec["options"] = list(param.opt_range)
    if kind == "bool":
        spec["options"] = [False, True]
    return spec


def normalise_override(name, param, value):
    kind = kind_of(param)
    if kind == "bool":
        if not isinstance(value, bool):
            raise ExportError(f"{name} is true or false, not {value!r}")
        return value
    if kind == "categorical":
        options = list(param.opt_range)
        if not any(type(value) is type(o) and value == o for o in options):
            raise ExportError(f"{name} must be one of {options}, not {value!r}")
        return value
    if kind not in NUMERIC_KINDS:
        raise ExportError(f"{name} cannot be set from the command line")
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
        raise ExportError(f"{name} must be a number, not {value!r}")
    if kind == "int" and not isinstance(value, int):
        raise ExportError(f"{name} must be a whole number, not {value!r}")
    if not param.low <= value <= param.high:
        raise ExportError(f"{name} must be between {param.low} and {param.high}, not {value}")
    if kind == "decimal":
        rounded = round(value, param.decimals)
        if not math.isclose(rounded, value, rel_tol=0, abs_tol=1e-12):
            raise ExportError(f"{name} takes at most {param.decimals} decimals, not {value}")
        return rounded
    return value


def normalise_special(name, value):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
        raise ExportError(f"{name} must be {SPECIAL_OVERRIDES[name]}, not {value!r}")
    value = float(value)
    if name == "stoploss":
        ok = -1.0 <= value < 0.0
    else:
        ok = 0.0 < value < 1.0
    if not ok:
        raise ExportError(f"{name} must be {SPECIAL_OVERRIDES[name]}, not {value}")
    return value


def resolve_overrides(strategy, raw):
    """Check raw overrides against a strategy whose parameters are loaded. Returns the
    values as the strategy will hold them."""
    params = dict(strategy.enumerate_parameters())
    resolved = {}
    for name, value in raw.items():
        if name in params:
            if not params[name].load:
                raise ExportError(f"{name} is fixed in the strategy and cannot be changed")
            resolved[name] = normalise_override(name, params[name], value)
        elif name in SPECIAL_OVERRIDES:
            resolved[name] = normalise_special(name, value)
        else:
            allowed = sorted(set(params) | set(SPECIAL_OVERRIDES))
            raise ExportError(f"{name} is not a parameter of {type(strategy).__name__}; "
                              f"allowed: {', '.join(allowed)}")
    return resolved


def set_overrides(strategy, overrides):
    params = dict(strategy.enumerate_parameters())
    for name, value in overrides.items():
        if name in params:
            params[name].value = value
        else:
            setattr(strategy, name, value)


def install_overrides(strategy, overrides):
    """Hold the overrides through freqtrade's own parameter loading.

    ft_bot_start runs bot_start first and loads the parameter file afterwards, so both
    steps are wrapped: the values are set again after each load and before bot_start.
    """
    changed = []  # what bot_start did to the values, before freqtrade's second load
    if not overrides:
        return changed
    load = strategy.ft_load_hyper_params
    start = strategy.bot_start

    def load_then_set(*args, **kwargs):
        load(*args, **kwargs)
        set_overrides(strategy, overrides)

    def set_then_start(*args, **kwargs):
        load_then_set()
        result = start(*args, **kwargs)
        changed.extend(differences(strategy, overrides))
        return result

    strategy.ft_load_hyper_params = load_then_set
    strategy.bot_start = set_then_start
    return changed


def differences(strategy, overrides):
    """Messages for each override the strategy no longer holds."""
    params = dict(strategy.enumerate_parameters())
    found = []
    for name, value in overrides.items():
        now = params[name].value if name in params else getattr(strategy, name, None)
        if now != value:
            found.append(f"the strategy changed {name} to {now} after the variant set {value}; "
                         "this variant was not run as asked")
    return found


class Runner:
    def __init__(self, root, strategy_file, name, pair, timeframe, workdir):
        self.root = Path(root)
        self.source = strategy_file
        self.name = name
        self.pair = pair
        base = self.root / "user_data" / "strategies"
        self.workdir = Path(workdir)
        self.stage = self.workdir / "user_data" / "strategies" / "one"
        self.stage.mkdir(parents=True)
        shutil.copy(strategy_file, self.stage / strategy_file.name)
        params = strategy_file.with_suffix(".json")
        self.params_file = params if params.is_file() else None
        if self.params_file:
            shutil.copy(params, self.stage / params.name)
        self.helpers = local_imports(strategy_file, [strategy_file.parent, base])
        copy_helpers(self.helpers, self.stage)
        (self.stage / "signal_bus_mixin.py").write_text(SIGNAL_BUS_STUB)
        sys.path.insert(0, str(self.stage))
        self.timeframe = timeframe
        self.overrides = {}

    def load(self):
        """A fresh strategy instance, so that no state carries between runs."""
        from freqtrade.enums import CandleType, RunMode, TradingMode
        from freqtrade.resolvers import StrategyResolver

        futures = ":" in self.pair
        config = {
            "strategy": self.name,
            "strategy_path": str(self.stage),
            "user_data_dir": self.workdir / "user_data",
            "datadir": self.workdir / "user_data" / "data",
            "dry_run": True,
            "runmode": RunMode.BACKTEST,
            "stake_currency": self.pair.split("/")[1].split(":")[0],
            "stake_amount": "unlimited",
            "trading_mode": TradingMode.FUTURES if futures else TradingMode.SPOT,
            "candle_type_def": CandleType.FUTURES if futures else CandleType.SPOT,
            "exchange": {"name": "binance", "pair_whitelist": [self.pair]},
        }
        if self.timeframe:
            config["timeframe"] = self.timeframe
        return StrategyResolver.load_strategy(config)

    def analyse(self, frame, store, begin, startup):
        from freqtrade.enums import RunMode

        strategy = self.load()
        close_time = frame["date"].iloc[-1] + tf_delta(strategy.timeframe)
        provider = LocalDataProvider(store, [self.pair], strategy.timeframe, startup, begin,
                                     close_time, RunMode.BACKTEST)
        strategy.dp = provider
        strategy.wallets = None
        if hasattr(strategy, "_load_signals"):
            strategy._load_signals = lambda: dict(NEUTRAL_SIGNALS)
        changed = install_overrides(strategy, self.overrides)
        strategy.ft_bot_start()
        meta = {"pair": self.pair}
        result = strategy.advise_indicators(frame.copy().reset_index(drop=True), meta)
        result = strategy.advise_entry(result, meta)
        result = strategy.advise_exit(result, meta)
        if len(result) != len(frame):
            raise ExportError(f"strategy changed the row count ({len(frame)} -> {len(result)})")
        problems = changed + differences(strategy, self.overrides)
        if problems:
            raise ExportError(problems[0])
        self.last = strategy  # parameters are only applied once it has started
        return result.reset_index(drop=True)


def flags(frame, column):
    if column not in frame:
        return np.zeros(len(frame), dtype=bool)
    return (pd.to_numeric(frame[column], errors="coerce") == 1).to_numpy()


def differing_rows(full, part, rtol):
    """Boolean mask per column of rows where `part` disagrees with `full`."""
    out = {}
    for column in part.columns:
        if column in OHLCV or column.startswith("date"):
            continue
        a, b = part[column], full[column] if column in full else None
        if b is None:
            out[column] = np.ones(len(part), dtype=bool)
            continue
        if pd.api.types.is_numeric_dtype(a) and pd.api.types.is_numeric_dtype(b):
            x = a.to_numpy(dtype=float, na_value=np.nan)
            y = b.to_numpy(dtype=float, na_value=np.nan)
            same = np.isclose(x, y, rtol=rtol, atol=rtol * 1e-3, equal_nan=True)
        else:
            x, y = a.astype(object), b.astype(object)
            same = ((x == y) | (x.isna() & y.isna())).to_numpy(dtype=bool)
        if not same.all():
            out[column] = ~same
    for column in ("enter_long", "enter_short", "exit_long", "exit_short"):
        diff = flags(full, column) != flags(part, column)
        out.pop(column, None)
        if diff.any():
            out[column] = diff
    return out


def is_signal_column(name):
    return name in ("enter_long", "enter_short", "exit_long", "exit_short")


def sample_points(full, first, count):
    """Cut rows: half on rows with signals, the rest spread over the range."""
    n = len(full)
    if count <= 0 or n - first < 2:
        return []
    signal = np.zeros(n, dtype=bool)
    for _, _, column in SIGNAL_COLUMNS:
        signal |= flags(full, column)
    rows = np.flatnonzero(signal[first:n - 1]) + first
    points = set()
    if len(rows):
        take = min(len(rows), count // 2 or 1)
        points.update(rows[np.linspace(0, len(rows) - 1, take).astype(int)].tolist())
    for row in np.linspace(first, n - 2, count).astype(int).tolist():
        if len(points) >= count:
            break
        points.add(row)
    return sorted(points)


def check_lookahead(runner, full, candles, store, begin, startup, first, count):
    points = sample_points(full, first, count)
    columns, bad_points, signal_points, errors, rows = set(), 0, 0, [], 0
    for point in points:
        try:
            part = runner.analyse(candles.iloc[:point + 1], store, begin, startup)
        except Exception as error:  # noqa: BLE001 - any strategy failure is "unchecked"
            errors.append(f"{type(error).__name__}: {error}"[:200])
            continue
        # Every row of the cut run is compared, not only its last one.
        diff = differing_rows(full.iloc[:point + 1].reset_index(drop=True), part, 1e-8)
        diff = {c: m[first:] for c, m in diff.items() if m[first:].any()}
        if diff:
            bad_points += 1
            columns.update(diff)
            rows = max(rows, int(np.logical_or.reduce(list(diff.values())).sum()))
            signal_points += any(is_signal_column(c) for c in diff)
    if bad_points:
        status = "biased"
    elif errors or not points:
        status = "unchecked"
    else:
        status = "clean"
    return {"status": status, "points": len(points), "mismatches": bad_points,
            "signal_mismatches": int(signal_points), "max_rows_differing": rows,
            "columns": sorted(columns)[:40], "errors": errors[:3]}


def check_warmup(runner, full, candles, store, startup, first, count):
    """Recompute on a live-sized window (startup candles) and compare the last row."""
    n = len(full)
    lowest = max(first, startup + 1)
    if count <= 0 or lowest >= n:
        return {"status": "unchecked", "points": 0, "mismatches": 0, "columns": []}
    points = sorted(set(np.linspace(lowest, n - 1, count).astype(int).tolist()))
    columns, bad, errors = set(), 0, 0
    for point in points:
        window = candles.iloc[point - startup:point + 1]
        try:
            # Same rule as the full run: informative data is kept from the window's
            # start, so the window sees only as much history as a live run would.
            part = runner.analyse(window, store, window["date"].iloc[0]
                                  + startup * tf_delta(runner.timeframe), startup)
        except Exception:  # noqa: BLE001
            errors += 1
            continue
        diff = differing_rows(full.iloc[point - startup:point + 1].reset_index(drop=True),
                              part, 1e-3)
        last = [c for c, mask in diff.items() if mask[-1]]
        if last:
            bad += 1
            columns.update(last)
    status = "drift" if bad else ("unchecked" if errors else "ok")
    return {"status": status, "points": len(points), "mismatches": bad,
            "columns": sorted(columns)[:40]}


def parse_timerange(text):
    if not text:
        return None, None
    parts = text.split("-")
    if len(parts) != 2:
        raise ExportError("--timerange must look like 20240101-20260101 (either side optional)")
    try:
        return tuple(pd.Timestamp(datetime.strptime(p, "%Y%m%d"), tz="UTC") if p else None
                     for p in parts)
    except ValueError as error:
        raise ExportError(f"bad --timerange: {error}") from error


def signal_lines(frame, first, can_short):
    lines, dropped_short = [], 0
    masks = [(side, kind, flags(frame, column)) for side, kind, column in SIGNAL_COLUMNS]
    times = frame["date"].astype("datetime64[ms, UTC]").astype("int64").to_numpy()
    for row in range(first, len(frame)):
        for side, kind, mask in masks:
            if not mask[row]:
                continue
            if side == "short" and not can_short:
                dropped_short += kind == "entry"
                continue
            line = {"t": int(times[row]), "side": side, "kind": kind, "tag": ""}
            column = "enter_tag" if kind == "entry" else "exit_tag"
            if column in frame:
                tag = frame[column].iloc[row]
                if isinstance(tag, str):
                    line["tag"] = tag[:100]
            lines.append(line)
    return lines, int(dropped_short)


def unmodelled(strategy):
    from freqtrade.strategy import IStrategy

    names = [n for n in CALLBACKS
             if getattr(type(strategy), n, None) is not getattr(IStrategy, n, None)]
    if getattr(strategy, "protections", None):
        names.append("protections")
    if getattr(strategy, "position_adjustment_enable", False):
        names.append("position_adjustment")
    return sorted(names)


def export(args):
    block_network()
    logging.basicConfig(level=logging.ERROR)
    root = Path(args.algotrading).resolve()
    strategy_file, info = find_strategy(root, args.strategy, args.include_generated,
                                        args.include_archived, args.strategy_file)
    native = info["timeframe"]
    if args.timeframe and native and args.timeframe != native:
        print(f"warning: {args.strategy} is written for {native}; running it on "
              f"{args.timeframe} because --timeframe asked for that", file=sys.stderr)
    with tempfile.TemporaryDirectory(prefix="fs-signals-") as workdir:
        # Strategies that read live signal files get an empty folder, never the live one.
        os.environ["SHARED_CONFIG_DIR"] = str(Path(workdir) / "no-shared-config")
        try:
            runner = Runner(root, strategy_file, args.strategy, args.pair, args.timeframe, workdir)
            missing = unresolved_imports(strategy_file, runner.helpers)
            if missing:
                raise ExportError("needs module " + ", ".join(missing) + ", which is neither "
                                  "installed in the freqtrade environment nor a file beside "
                                  "the strategy or in user_data/strategies")
            strategy = runner.load()
        except ExportError:
            raise
        except Exception as error:  # noqa: BLE001 - every load failure gets a plain reason
            raise ExportError(load_error_reason(error)) from error
        variant = parse_overrides(args.set, args.variant_file)
        if variant:
            strategy.ft_load_hyper_params()  # same loading as bot_start, to see the parameters
            runner.overrides = resolve_overrides(strategy, variant)
        timeframe = strategy.timeframe
        runner.timeframe = timeframe
        startup = int(strategy.startup_candle_count or 0)
        store = CandleStore(root, timeframe)
        all_candles = store.get(args.pair, timeframe)
        if all_candles.empty:
            raise ExportError(f"no {timeframe} candles for {args.pair} under {root}/user_data/data")
        start, end = parse_timerange(args.timerange)
        if end is not None:
            all_candles = all_candles[all_candles["date"] < end]
        # Like freqtrade backtesting: warm-up candles come before the requested start.
        start_row = 0 if start is None else int((all_candles["date"] < start).sum())
        lead = max(0, start_row - startup)
        candles = all_candles.iloc[lead:].reset_index(drop=True)
        first = start_row - lead if start_row >= startup else min(startup, len(candles))
        if first >= len(candles):
            raise ExportError("no candles left in the range after warm-up")
        begin = candles["date"].iloc[0] + startup * tf_delta(timeframe)

        full = runner.analyse(candles, store, begin, startup)
        strategy = runner.last
        lines, dropped_short = signal_lines(full, first, bool(strategy.can_short))
        lookahead = check_lookahead(runner, full, candles, store, begin, startup, first,
                                    args.lookahead_points)
        warmup = check_warmup(runner, full, candles, store, startup, first,
                              min(args.lookahead_points, 8))

        import freqtrade

        times = candles["date"].astype("datetime64[ms, UTC]").astype("int64")
        header = {
            "schema": SCHEMA,
            "strategy": args.strategy,
            "strategy_file": info["file"],
            "strategy_sha256": sha256_file(strategy_file),
            "params_sha256": sha256_file(runner.params_file) if runner.params_file else None,
            "helper_sha256": {m: digest_path(p) for m, p in sorted(runner.helpers.items())},
            "algotrading_revision": git_revision(root),
            "freqtrade_version": freqtrade.__version__,
            "fingerprint": fingerprint(root, strategy_file, args.strategy, args.pair, timeframe,
                                       args.timerange, args.lookahead_points, variant),
            "variant": variant,
            "param_space": {name: parameter_spec(strategy, name, parameter)
                            for name, parameter in strategy.enumerate_parameters()},
            "archived": info["archived"],
            "quarantined": info["quarantined"],
            "pair": args.pair,
            "timeframe": timeframe,
            "native_timeframe": native,
            "timeframe_override": bool(native and timeframe != native),
            "range": {"start": int(times.iloc[first]), "end": int(times.iloc[-1])},
            "candle_sha256": store.used[f"{args.pair} {timeframe}"].get("sha256"),
            "informative": {k: v for k, v in sorted(store.used.items())
                            if k != f"{args.pair} {timeframe}"},
            "missing_data": sorted(store.missing),
            "bars": len(candles) - first,
            "stoploss": float(strategy.stoploss),
            "minimal_roi": {str(k): float(v) for k, v in strategy.minimal_roi.items()},
            "trailing_stop": bool(strategy.trailing_stop),
            "trailing_stop_positive": strategy.trailing_stop_positive,
            "trailing_stop_positive_offset": float(strategy.trailing_stop_positive_offset or 0),
            "trailing_only_offset_is_reached": bool(strategy.trailing_only_offset_is_reached),
            "use_exit_signal": bool(strategy.use_exit_signal),
            "exit_profit_only": bool(strategy.exit_profit_only),
            "exit_profit_offset": float(strategy.exit_profit_offset or 0),
            "ignore_roi_if_entry_signal": bool(strategy.ignore_roi_if_entry_signal),
            "can_short": bool(strategy.can_short),
            "dropped_short_entries": dropped_short,
            "startup_candle_count": startup,
            "params": {name: parameter.value
                       for name, parameter in strategy.enumerate_parameters()},
            "lookahead": lookahead,
            "warmup": warmup,
            "neutralised": {"signal_bus": NEUTRAL_SIGNALS, "network": "refused",
                            "shared_config_dir": "empty folder",
                            "files_beside_strategy": "only the strategy, its params and local imports"},
            "not_modelled": unmodelled(strategy),
        }
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    partial = out.with_name(out.name + ".partial")
    with open(partial, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(header, default=_plain, allow_nan=False) + "\n")
        for line in lines:
            handle.write(json.dumps(line) + "\n")
    os.replace(partial, out)
    return header, lines


def _plain(value):
    if isinstance(value, np.generic):
        return value.item()
    return str(value)


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--algotrading", required=True, help="path of the algotrading checkout")
    parser.add_argument("--strategy", required=True, help="strategy class name")
    parser.add_argument("--strategy-file", help="file relative to user_data/strategies")
    parser.add_argument("--pair", required=True, help="for example BTC/USDT:USDT")
    parser.add_argument("--timeframe", help="defaults to the strategy's own")
    parser.add_argument("--timerange", help="for example 20240101-20260101")
    parser.add_argument("--out", required=True)
    parser.add_argument("--lookahead-points", type=int, default=25,
                        help="cut points for the check; 0 records 'unchecked'")
    parser.add_argument("--include-generated", action="store_true")
    parser.add_argument("--include-archived", action="store_true")
    parser.add_argument("--set", action="append", metavar="NAME=JSON",
                        help="run with one parameter changed, for example --set ema_fast=7; "
                             "repeat for more; the value is JSON")
    parser.add_argument("--variant-file", help="JSON object of parameter changes, as --set")
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        header, lines = export(args)
    except ExportError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    except Exception as error:  # noqa: BLE001 - the strategy's own code failed while running
        print(f"error: strategy failed while running: {type(error).__name__}: {error}",
              file=sys.stderr)
        return 3
    print(f"{args.strategy} {args.pair} {header['timeframe']}: {len(lines)} signals, "
          f"look-ahead {header['lookahead']['status']}, warm-up {header['warmup']['status']} "
          f"-> {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
