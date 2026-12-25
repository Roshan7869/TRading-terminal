import json
import subprocess
import sys
from pathlib import Path

import pandas as pd
import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(HERE))

freqtrade = pytest.importorskip("freqtrade")
import export_signals  # noqa: E402
from test_export import TOY, candles  # noqa: E402

BATCH = str(HERE / "export_batch.py")


@pytest.fixture
def batch_repo(tmp_path):
    strategies = tmp_path / "user_data" / "strategies"
    (strategies / "_archived" / "lookahead_x").mkdir(parents=True)
    (tmp_path / "user_data" / "data" / "binance" / "futures").mkdir(parents=True)
    candles().to_feather(
        tmp_path / "user_data" / "data" / "binance" / "futures" / "BTC_USDT_USDT-1h-futures.feather")
    (strategies / "good.py").write_text(TOY.format(name="Good", shift=1, extra="pass"))
    (strategies / "broken.py").write_text(
        TOY.format(name="Broken", shift=1, extra="pass").replace(
            "from signal_bus_mixin", "from no_such_module import thing\nfrom signal_bus_mixin"))
    (strategies / "_archived" / "lookahead_x" / "old.py").write_text(
        TOY.format(name="Old", shift=-1, extra="pass"))
    # A 4h strategy with no 4h candle file: must be skipped, never run on 1h data.
    (strategies / "slow.py").write_text(
        TOY.format(name="Slow", shift=1, extra="pass").replace('timeframe = "1h"', 'timeframe = "4h"'))
    return tmp_path


def batch(repo, out, *extra):
    done = subprocess.run(
        [sys.executable, BATCH, "--algotrading", str(repo), "--out", str(out),
         "--pairs", "BTC/USDT:USDT", "--jobs", "2", "--lookahead-points", "8", *extra],
        capture_output=True, text=True)
    summary = json.loads((out / "summary.json").read_text())
    return done, {r["strategy"]: r for r in summary["results"]}, summary


def test_batch_continues_after_a_broken_strategy_and_summarises(batch_repo, tmp_path):
    out = tmp_path / "out"
    done, results, summary = batch(batch_repo, out, "--include-archived")
    assert done.returncode == 1  # a failure is reported in the exit code ...
    assert results["Good"]["status"] == "ok" and results["Good"]["lookahead"] == "clean"
    assert results["Broken"]["status"] == "failed"
    assert "needs module no_such_module" in results["Broken"]["reason"]  # ... with a reason
    assert results["Slow"]["status"] == "skipped" and "4h" in results["Slow"]["reason"]
    assert results["Old"]["status"] == "ok" and "archived" in results["Old"]["marks"]
    assert summary["counts"]["ok"] == 2 and summary["counts"]["failed"] == 1
    assert (out / "Good__BTC_USDT_USDT__1h.jsonl").is_file()
    text = (out / "summary.txt").read_text()
    assert "Good" in text and "needs module no_such_module" in text


def test_archived_is_skipped_without_the_flag(batch_repo, tmp_path):
    done, results, _ = batch(batch_repo, tmp_path / "out")
    assert results["Old"]["status"] == "skipped"
    assert "--include-archived" in results["Old"]["reason"]


def test_unchanged_outputs_are_skipped_and_changes_rerun(batch_repo, tmp_path):
    out = tmp_path / "out"
    batch(batch_repo, out)
    target = out / "Good__BTC_USDT_USDT__1h.jsonl"
    before = target.stat().st_mtime_ns
    _, results, _ = batch(batch_repo, out)
    assert results["Good"]["status"] == "skipped"
    assert "up to date" in results["Good"]["reason"]
    assert results["Good"]["lookahead"] == "clean"
    assert target.stat().st_mtime_ns == before

    source = batch_repo / "user_data" / "strategies" / "good.py"
    source.write_text(source.read_text() + "\n# edited\n")
    _, results, _ = batch(batch_repo, out)
    assert results["Good"]["status"] == "ok"


def test_native_timeframe_with_a_candle_file_runs_on_its_own_timeframe(batch_repo, tmp_path):
    folder = batch_repo / "user_data" / "data" / "binance" / "futures"
    export_signals.resample(candles(), "4h", "1h").to_feather(folder / "BTC_USDT_USDT-4h-futures.feather")
    _, results, _ = batch(batch_repo, tmp_path / "out")
    assert results["Slow"]["status"] == "ok"
    assert results["Slow"]["timeframe"] == "4h"
    assert results["Good"]["timeframe"] == "1h"
