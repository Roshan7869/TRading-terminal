import hashlib
import json
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(HERE))

freqtrade = pytest.importorskip("freqtrade")
import export_batch  # noqa: E402
import export_signals  # noqa: E402
from test_export import candles  # noqa: E402

EXPORT = str(HERE / "export_signals.py")
BATCH = str(HERE / "export_batch.py")
PAIR = "BTC/USDT:USDT"

PARAM = '''
from freqtrade.strategy import (IStrategy, IntParameter, DecimalParameter,
                                CategoricalParameter, BooleanParameter)
from signal_bus_mixin import SignalBusMixin


class {name}(IStrategy, SignalBusMixin):
    INTERFACE_VERSION = 3
    timeframe = "1h"
    stoploss = -0.1
    minimal_roi = {{"0": 0.2}}
    startup_candle_count = 30
    window = IntParameter(5, 30, default=10, space="buy", optimize=True, load=True)
    lead = IntParameter(0, 3, default=0, space="buy", optimize=True, load=True)
    scale = DecimalParameter(0.5, 2.0, default=1.0, decimals=1, space="sell", optimize=True,
                             load=True)
    mode = CategoricalParameter(["fast", "slow"], default="fast", space="buy", optimize=True,
                                load=True)
    use_flag = BooleanParameter(default=True, space="buy", optimize=True, load=True)

    def bot_start(self, **kwargs):
        {start}

    def populate_indicators(self, df, metadata):
        {indicators}
        df["mean"] = df["close"].rolling(self.window.value).mean()
        df["next"] = df["close"].shift(-self.lead.value)
        return df

    def populate_entry_trend(self, df, metadata):
        df.loc[df["next"] > df["mean"] * self.scale.value, "enter_long"] = 1
        df["enter_tag"] = self.seen
        return df

    def populate_exit_trend(self, df, metadata):
        df.loc[df["next"] < df["mean"], "exit_long"] = 1
        return df
'''

SEEN = 'self.seen = str(self.window.value)'


def param_strategy(name, start=SEEN, indicators="pass"):
    return PARAM.format(name=name, start=start, indicators=indicators)


@pytest.fixture
def vrepo(tmp_path):
    strategies = tmp_path / "user_data" / "strategies"
    strategies.mkdir(parents=True)
    (tmp_path / "user_data" / "data" / "binance" / "futures").mkdir(parents=True)
    candles().to_feather(
        tmp_path / "user_data" / "data" / "binance" / "futures" / "BTC_USDT_USDT-1h-futures.feather")
    (strategies / "param.py").write_text(param_strategy("Param"))
    return tmp_path


def export_one(repo, name, *extra):
    """Run export_signals.py; returns (returncode, stderr, header, signals)."""
    out = repo / f"{name}-{len(list(repo.glob('*.jsonl')))}.jsonl"
    done = subprocess.run(
        [sys.executable, EXPORT, "--algotrading", str(repo), "--strategy", name,
         "--pair", PAIR, "--out", str(out), *extra],
        capture_output=True, text=True)
    if done.returncode != 0:
        return done.returncode, done.stderr, None, None
    lines = [json.loads(line) for line in out.read_text().splitlines()]
    return 0, done.stderr, lines[0], lines[1:]


def run(repo, name, *extra):
    code, err, header, signals = export_one(repo, name, *extra)
    assert code == 0, err
    return header, signals


def batch(repo, out, *extra):
    done = subprocess.run(
        [sys.executable, BATCH, "--algotrading", str(repo), "--out", str(out),
         "--pairs", PAIR, "--jobs", "2", "--lookahead-points", "8", *extra],
        capture_output=True, text=True)
    return done


def write_grid(repo, grid, name="grid.json"):
    path = repo / name
    path.write_text(json.dumps(grid))
    return path


def test_override_reaches_bot_start_and_the_signals(vrepo):
    plain_header, plain = run(vrepo, "Param")
    header, signals = run(vrepo, "Param", "--set", "window=7")
    assert plain_header["variant"] == {}
    assert plain_header["param_space"]["window"]["default"] == 10
    assert header["variant"] == {"window": 7}
    assert header["params"]["window"] == 7
    assert {s["tag"] for s in plain if s["kind"] == "entry"} == {"10"}  # bot_start saw the coded default
    assert {s["tag"] for s in signals if s["kind"] == "entry"} == {"7"}  # and the override, through bot_start
    assert [(s["t"], s["side"], s["kind"]) for s in signals] != [
        (s["t"], s["side"], s["kind"]) for s in plain]


def test_look_ahead_check_uses_the_override(vrepo):
    header, _ = run(vrepo, "Param")
    assert header["lookahead"]["status"] == "clean"
    header, _ = run(vrepo, "Param", "--set", "lead=2")
    assert header["lookahead"]["status"] == "biased"
    assert "next" in header["lookahead"]["columns"]


def test_param_space_describes_every_parameter(vrepo):
    header, _ = run(vrepo, "Param")
    space = header["param_space"]
    assert space["window"] == {"type": "int", "space": "buy", "default": 10, "low": 5, "high": 30}
    assert space["scale"]["type"] == "decimal" and space["scale"]["decimals"] == 1
    assert space["mode"]["type"] == "categorical" and space["mode"]["options"] == ["fast", "slow"]
    assert space["use_flag"]["type"] == "bool" and space["use_flag"]["options"] == [False, True]


def test_stoploss_and_trailing_stop_can_be_overridden(vrepo):
    header, _ = run(vrepo, "Param", "--set", "stoploss=-0.2",
                    "--set", "trailing_stop_positive=0.05")
    assert header["stoploss"] == -0.2
    assert header["trailing_stop_positive"] == 0.05
    assert header["variant"] == {"stoploss": -0.2, "trailing_stop_positive": 0.05}


def test_variant_file_and_set_combine(vrepo, tmp_path):
    variant = tmp_path / "variant.json"
    variant.write_text(json.dumps({"window": 8}))
    header, signals = run(vrepo, "Param", "--variant-file", str(variant), "--set", "scale=0.9")
    assert header["variant"] == {"window": 8, "scale": 0.9}
    assert {s["tag"] for s in signals if s["kind"] == "entry"} == {"8"}


@pytest.mark.parametrize("args, message", [
    (["--set", "window=99"], "between 5 and 30"),
    (["--set", "window=2.5"], "must be a whole number"),
    (["--set", "window=true"], "must be a number, not True"),
    (["--set", "scale=5"], "between 0.5 and 2.0"),
    (["--set", "mode=\"medium\""], "must be one of ['fast', 'slow']"),
    (["--set", "use_flag=1"], "true or false"),
    (["--set", "stoploss=0.5"], "from -1 up to, but not including, 0"),
    (["--set", "trailing_stop_positive=1.5"], "above 0 and below 1"),
    (["--set", "nope=1"], "is not a parameter of Param"),
    (["--set", "window"], "must look like NAME=VALUE"),
    (["--set", "window=abc"], "must be JSON"),
    (["--set", "window=NaN"], "must be JSON"),
    (["--set", "window=1", "--set", "window=2"], "set more than once"),
])
def test_bad_values_are_refused_with_a_plain_reason(vrepo, args, message):
    code, err, _, _ = export_one(vrepo, "Param", *args)
    assert code == 2, err
    assert message in err
    assert "Traceback" not in err


def test_variant_file_must_hold_an_object(vrepo, tmp_path):
    variant = tmp_path / "variant.json"
    variant.write_text("[1, 2]")
    code, err, _, _ = export_one(vrepo, "Param", "--variant-file", str(variant))
    assert code == 2
    assert "must hold one JSON object" in err


def test_fixed_parameter_cannot_be_overridden(vrepo):
    (vrepo / "user_data" / "strategies" / "fixed.py").write_text(
        param_strategy("Fixed").replace('space="buy", optimize=True, load=True)',
                                        'space="buy", optimize=True, load=False)', 1))
    code, err, _, _ = export_one(vrepo, "Fixed", "--set", "window=7")
    assert code == 2
    assert "fixed in the strategy" in err


def test_strategy_that_resets_an_override_is_refused(vrepo):
    (vrepo / "user_data" / "strategies" / "reset.py").write_text(
        param_strategy("Reset", start="self.seen = 'x'; self.window.value = 10"))
    code, err, _, _ = export_one(vrepo, "Reset", "--set", "window=7")
    assert code == 2, err
    assert "changed window to 10" in err
    assert "Traceback" not in err


def test_fingerprint_changes_only_with_a_variant(vrepo):
    strategy = vrepo / "user_data" / "strategies" / "param.py"
    base = export_signals.fingerprint(vrepo, strategy, "Param", PAIR, "1h", None, 25)
    assert base == export_signals.fingerprint(vrepo, strategy, "Param", PAIR, "1h", None, 25, {})
    header, _ = run(vrepo, "Param")
    assert header["fingerprint"] == base
    varied = export_signals.fingerprint(vrepo, strategy, "Param", PAIR, "1h", None, 25,
                                        {"window": 7})
    assert varied != base
    assert varied == export_signals.fingerprint(vrepo, strategy, "Param", PAIR, "1h", None, 25,
                                                {"window": 7})


def test_variant_key_hand_computed():
    text = '{"a":1}'
    assert export_signals.canonical_variant({"a": 1}) == text
    assert export_signals.variant_key({"a": 1}) == hashlib.sha256(text.encode()).hexdigest()[:10]
    assert export_signals.variant_key({"a": 1}) == "015abd7f5c"


def test_grid_expands_to_the_cartesian_product(tmp_path):
    grid = write_grid(tmp_path, {"strategy": "Param",
                                 "params": {"window": [7, 9], "scale": [0.5, 1.0]}})
    name, strategy_file, variants = export_batch.load_grid(grid)
    assert name == "Param" and strategy_file is None
    assert len(variants) == 4
    assert {(v["window"], v["scale"]) for v in variants} == {(7, 0.5), (7, 1.0),
                                                             (9, 0.5), (9, 1.0)}


def test_grid_removes_duplicates_and_enforces_the_limit(tmp_path):
    grid = write_grid(tmp_path, {"strategy": "Param", "params": {"window": [7, 7, 9]}})
    assert len(export_batch.load_grid(grid)[2]) == 2
    grid = write_grid(tmp_path, {"strategy": "Param",
                                 "params": {"window": list(range(5, 70))}}, "big.json")
    with pytest.raises(export_batch.GridError, match="more than 64"):
        export_batch.load_grid(grid)


@pytest.mark.parametrize("content, message", [
    ("not json", "not valid JSON"),
    ('{"params": {"window": [1]}}', "needs \"strategy\""),
    ('{"strategy": "Param", "params": {}}', "at least one parameter"),
    ('{"strategy": "Param", "params": {"window": []}}', "non-empty list"),
    ('{"strategy": "Param", "params": {"window": NaN}}', "not valid JSON"),
    ("[1]", "one JSON object"),
])
def test_grid_file_errors_are_plain(tmp_path, content, message):
    path = tmp_path / "grid.json"
    path.write_text(content)
    with pytest.raises(export_batch.GridError, match=message):
        export_batch.load_grid(path)


def test_grid_run_writes_variant_files_and_a_separate_summary(vrepo):
    grid = write_grid(vrepo, {"strategy": "Param",
                              "params": {"window": [7, 9], "scale": [0.5, 1.0]}})
    out = vrepo / "out"
    done = batch(vrepo, out, "--grid", str(grid))
    assert done.returncode == 0, done.stderr + done.stdout
    variants = export_batch.load_grid(grid)[2]
    for variant in variants:
        key = export_signals.variant_key(variant)
        path = out / f"Param__v-{key}__BTC_USDT_USDT__1h.jsonl"
        assert path.is_file()
        assert read_variant(path) == variant
    assert not (out / "Param__BTC_USDT_USDT__1h.jsonl").exists()
    assert not (out / "summary.json").exists()
    summary = json.loads((out / "summary-grid.json").read_text())
    assert summary["counts"]["ok"] == 4
    assert sorted(export_signals.canonical_variant(r["variant"]) for r in summary["results"]) == sorted(
        export_signals.canonical_variant(v) for v in variants)
    assert (out / "summary-grid.txt").is_file()


def test_grid_runs_on_the_timeframe_asked_for(vrepo):
    source = vrepo / "user_data" / "strategies" / "param.py"
    source.write_text(source.read_text().replace('timeframe = "1h"', 'timeframe = "4h"'))
    assert 'timeframe = "4h"' in source.read_text()
    grid = write_grid(vrepo, {"strategy": "Param", "params": {"window": [7]}})
    done = batch(vrepo, vrepo / "out", "--grid", str(grid), "--timeframe", "1h")
    assert done.returncode == 0, done.stderr + done.stdout
    assert [p.name.split("__")[-1] for p in (vrepo / "out").glob("*.jsonl")] == ["1h.jsonl"]


def test_variants_of_namesakes_do_not_overwrite_each_other(vrepo):
    source = vrepo / "user_data" / "strategies" / "param.py"
    source.with_name("param2.py").write_text(source.read_text())
    for number, file in enumerate(["param.py", "param2.py"]):
        grid = write_grid(vrepo, {"strategy": "Param", "strategy_file": file,
                                  "params": {"window": [7]}}, f"{number}.json")
        assert batch(vrepo, vrepo / "out", "--grid", str(grid)).returncode == 0
    assert len(list((vrepo / "out").glob("*.jsonl"))) == 2


def test_a_value_with_too_many_decimals_is_refused(vrepo):
    code, err, _, _ = export_one(vrepo, "Param", "--set", "scale=1.04")
    assert code == 2
    assert "at most 1 decimals" in err


def read_variant(path):
    return json.loads(path.read_text().splitlines()[0])["variant"]


def test_progress_lines_in_plain_and_grid_modes(vrepo):
    (vrepo / "user_data" / "strategies" / "second.py").write_text(param_strategy("Second"))
    done = batch(vrepo, vrepo / "plain")
    progress = [line for line in done.stdout.splitlines() if line.startswith("PROGRESS ")]
    assert len(progress) == 2
    assert [re.match(r"PROGRESS (\d+/2) (\w+) ", line).group(1) for line in progress] == [
        "1/2", "2/2"]

    grid = write_grid(vrepo, {"strategy": "Param", "params": {"window": [7, 9]}})
    done = batch(vrepo, vrepo / "grid", "--grid", str(grid))
    progress = [line for line in done.stdout.splitlines() if line.startswith("PROGRESS ")]
    assert [re.match(r"PROGRESS (\d+/2) ", line).group(1) for line in progress] == ["1/2", "2/2"]


def test_sigterm_kills_running_exports_and_exits_143(vrepo):
    slow = PARAM.format(name="Slow", start=SEEN,
                        indicators="import time; time.sleep(120)")
    (vrepo / "user_data" / "strategies" / "slow.py").write_text(slow)
    grid = write_grid(vrepo, {"strategy": "Slow", "params": {"window": [7, 8, 9, 10]}})
    out = vrepo / "out"
    proc = subprocess.Popen(
        [sys.executable, BATCH, "--algotrading", str(vrepo), "--out", str(out),
         "--pairs", PAIR, "--jobs", "2", "--grid", str(grid)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    marker = str(out)
    deadline = time.time() + 60
    while time.time() < deadline and not live_commands(marker):
        time.sleep(0.2)
    assert live_commands(marker), "no export started"
    proc.send_signal(signal.SIGTERM)
    proc.communicate(timeout=60)
    assert proc.returncode == 143
    time.sleep(1)
    assert live_commands(marker) == []


def live_commands(marker):
    found = []
    for entry in Path("/proc").glob("[0-9]*"):
        try:
            cmd = (entry / "cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
        except OSError:
            continue
        if marker in cmd and "export_signals.py" in cmd:
            found.append(cmd)
    return found
