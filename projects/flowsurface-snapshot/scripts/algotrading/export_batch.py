#!/usr/bin/env python3
"""Export signals for many strategies and pairs, with one summary.

Runs export_signals.py as a separate process for each strategy and pair, a few at
a time (--jobs, default 2). A failure is recorded and the run carries on. An output
whose fingerprint still matches the strategy, its helper files, its params and the
candle files is skipped. Nothing here imports strategy code.

With --grid FILE, one strategy is run for every combination of the parameter values
in the grid file. Each combination is a variant with its own output file.

Writes into --out: one .jsonl per strategy and pair, summary.json and summary.txt
(summary-grid.json and summary-grid.txt with --grid). Each finished export prints a
line "PROGRESS done/total text" for the terminal.
"""

import argparse
import itertools
import json
import os
import re
import signal
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import export_signals as es  # noqa: E402
from list_strategies import catalogue  # noqa: E402

BATCH_SCHEMA = "flowsurface-signals-batch-v1"
FOLDERS = ("top", "generated", "ssrn", "archived")
GRID_LIMIT = 64
MAX_GRID_BYTES = 1 << 16

DEFAULT_TIMEFRAME = "1h"
STOP = threading.Event()
RUNNING = set()
LOCK = threading.Lock()


class GridError(Exception):
    pass


def folder_of(item):
    parts = Path(item["file"]).parts[:-1]
    if "_archived" in parts:
        return "archived"
    if "generated" in parts:
        return "generated"
    if any(p.startswith("ssrn-") for p in parts):
        return "ssrn"
    return "top"


def marks_of(item, folder):
    marks = [folder]
    if item["quarantined"]:
        marks.append("quarantined")
    return marks


def slug(text):
    return re.sub(r"[^A-Za-z0-9._-]+", "_", text).strip("_")


def output_names(items):
    """File name per item. Plain strategy names, unless one name is used by two files."""
    counts = {}
    for item in items:
        counts[item["name"]] = counts.get(item["name"], 0) + 1
    names = {}
    for item in items:
        stem = item["name"]
        if counts[item["name"]] > 1:
            stem = slug(Path(item["file"]).with_suffix("").as_posix().replace("/", "_"))
        names[item["file"]] = stem
    return names


def read_header(path):
    """The header of an existing output, or None if it is missing or unreadable."""
    try:
        with open(path, encoding="utf-8") as handle:
            header = json.loads(handle.readline())
        with open(path, encoding="utf-8") as handle:
            signals = sum(1 for _ in handle) - 1
    except (OSError, ValueError):
        return None
    if header.get("schema") != es.SCHEMA:
        return None
    header["_signals"] = signals
    return header


def run_export(cmd, timeout):
    """Run one export; returns (returncode, stderr text, timed_out)."""
    with LOCK:
        if STOP.is_set():
            return None, "stopped by SIGTERM before it started", False
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                text=True, start_new_session=True)
        RUNNING.add(proc)
    try:
        _, err = proc.communicate(timeout=timeout)
        return proc.returncode, err or "", False
    except subprocess.TimeoutExpired:
        kill_group(proc)
        _, err = proc.communicate()
        return None, err or "", True
    finally:
        with LOCK:
            RUNNING.discard(proc)


def kill_group(proc):
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except OSError:
        pass


def stop_children():
    """Refuse to start new exports and kill the ones running."""
    with LOCK:
        STOP.set()
        for proc in list(RUNNING):
            kill_group(proc)


def failure_reason(err):
    lines = [line.strip() for line in err.splitlines() if line.strip()]
    for line in reversed(lines):
        if line.startswith("error: "):
            return line[len("error: "):]
    return lines[-1] if lines else "exporter exited without a message"


def variant_label(variant):
    return None if variant is None else f"v-{es.variant_key(variant)}"


def plan(item, pair, args, root, out_dir, names, variant=None):
    """Decide what to do for one strategy and pair. Returns a result dict, and a command if
    the export has to run."""
    result = {"strategy": item["name"], "file": item["file"], "folder": folder_of(item),
              "archived": item["archived"], "quarantined": item["quarantined"],
              "pair": pair, "timeframe": None, "status": None, "signals": None,
              "lookahead": None, "warmup": None, "reason": None, "output": None,
              "marks": marks_of(item, folder_of(item)), "variant": variant}
    if item["archived"] and not args.include_archived:
        result.update(status="skipped", reason="archived; pass --include-archived to run it")
        return result, None
    native = item["timeframe"]
    if native is None and variant is None:
        result.update(status="skipped", reason="timeframe is set in code, not as a plain value; "
                                               "run it alone with export_signals.py")
        return result, None
    data_tf = args.timeframe or DEFAULT_TIMEFRAME
    # A variant is compared with a plain export, so it runs on the timeframe asked for.
    run_tf = native if variant is None else args.timeframe or native or DEFAULT_TIMEFRAME
    if (variant is None and native != data_tf
            and es.CandleStore(root, native)._file(pair, native) is None):
        result.update(timeframe=native,
                      status="skipped",
                      reason=f"native timeframe {native} differs from {data_tf} and "
                             f"there is no {native} candle file for {pair}")
        return result, None
    result["timeframe"] = run_tf
    stem = names[item["file"]]
    infix = "" if variant is None else f"__{variant_label(variant)}"
    out = out_dir / f"{stem}{infix}__{slug(pair)}__{run_tf}.jsonl"
    result["output"] = out.name
    strategy_file = Path(root) / "user_data" / "strategies" / item["file"]
    fp = es.fingerprint(root, strategy_file, item["name"], pair, run_tf,
                        args.timerange, args.lookahead_points, variant)
    header = read_header(out) if out.is_file() else None
    if header and header.get("fingerprint") == fp and es.inputs_unchanged(root, header):
        result.update(status="skipped", reason="up to date (fingerprint unchanged)",
                      signals=header["_signals"],
                      lookahead=header["lookahead"]["status"],
                      warmup=header["warmup"]["status"])
        return result, None
    if out.exists():
        out.unlink()  # stale: never leave an old export that the terminal could load
    cmd = [sys.executable, "-I", str(HERE / "export_signals.py"),
           "--algotrading", str(root), "--strategy", item["name"],
           "--strategy-file", item["file"], "--pair", pair, "--timeframe", run_tf,
           "--out", str(out), "--lookahead-points", str(args.lookahead_points)]
    if args.timerange:
        cmd += ["--timerange", args.timerange]
    if item["generated"]:
        cmd.append("--include-generated")
    if item["archived"]:
        cmd.append("--include-archived")
    for name, value in (variant or {}).items():
        cmd += ["--set", f"{name}={json.dumps(value, allow_nan=False)}"]
    result["_out_path"] = out
    return result, cmd


def execute(result, cmd, out, timeout):
    code, err, timed_out = run_export(cmd, timeout)
    if timed_out:
        result.update(status="failed", reason=f"timed out after {timeout} s")
    elif code != 0:
        result.update(status="failed", reason=failure_reason(err))
    else:
        header = read_header(out)
        if header is None:
            result.update(status="failed", reason="exporter finished but wrote no output")
        else:
            result.update(status="ok", signals=header["_signals"],
                          lookahead=header["lookahead"]["status"],
                          warmup=header["warmup"]["status"],
                          reason=None)
    return result


def select(items, args):
    wanted = None if args.strategies in (None, "all") else set(args.strategies.split(","))
    folders = set(args.folders.split(","))
    def named(item):
        return item["name"] in wanted or Path(item["file"]).stem in wanted

    found = set()
    chosen = []
    for item in items:
        if wanted is not None and not named(item):
            continue
        if wanted is not None:
            found.update({item["name"], Path(item["file"]).stem} & wanted)
        if folder_of(item) in folders:
            chosen.append(item)
    missing = sorted((wanted or set()) - found)
    return chosen, missing


def reject_constant(text):
    raise ValueError(f"{text} is not allowed")


def load_grid(path):
    """(strategy name, strategy file or None, list of variants) from a grid file."""
    try:
        if Path(path).stat().st_size > MAX_GRID_BYTES:
            raise GridError("--grid file is larger than 64 KB")
        data = json.loads(Path(path).read_text(encoding="utf-8"), parse_constant=reject_constant)
    except OSError as error:
        raise GridError(f"cannot read --grid {path}: {error.strerror or error}") from error
    except ValueError as error:
        raise GridError(f"--grid {path} is not valid JSON: {error}") from error
    if not isinstance(data, dict):
        raise GridError("--grid must hold one JSON object")
    name = data.get("strategy")
    if not isinstance(name, str) or not name:
        raise GridError('--grid needs "strategy": the strategy class name')
    strategy_file = data.get("strategy_file")
    if strategy_file is not None and not isinstance(strategy_file, str):
        raise GridError('"strategy_file" must be a file name')
    params = data.get("params")
    if not isinstance(params, dict) or not params:
        raise GridError('"params" must name at least one parameter with a list of values')
    for key, values in params.items():
        if not isinstance(values, list) or not values:
            raise GridError(f'"params.{key}" must be a non-empty list of values')
    names = list(params)
    variants, seen = [], set()
    for combo in itertools.product(*(params[n] for n in names)):
        variant = dict(zip(names, combo))
        text = es.canonical_variant(variant)
        if text in seen:
            continue
        seen.add(text)
        variants.append(variant)
        if len(variants) > GRID_LIMIT:
            raise GridError(f"the grid makes more than {GRID_LIMIT} variants; "
                            "use fewer values")
    return name, strategy_file, variants


def grid_item(items, name, strategy_file):
    matches = [i for i in items
               if i["name"] == name and (strategy_file is None or i["file"] == strategy_file)]
    if not matches:
        raise GridError(f"strategy {name} not found in user_data/strategies")
    if len(matches) > 1:
        files = ", ".join(i["file"] for i in matches)
        raise GridError(f'{name} is defined in several files, set "strategy_file" in the grid: '
                        f"{files}")
    return matches[0]


def table(results):
    head = ["Strategy", "Pair", "TF", "Signals", "Look-ahead", "Status / reason", "Marks"]
    rows = []
    for r in results:
        status = r["status"] if r["status"] != "ok" else "ok"
        text = status if not r["reason"] else f"{status}: {r['reason']}"
        label = r["strategy"] if r.get("variant") is None else f"{r['strategy']} [{variant_label(r['variant'])}]"
        rows.append([label, r["pair"], r["timeframe"] or "-",
                     "-" if r["signals"] is None else str(r["signals"]),
                     r["lookahead"] or "-", text, ",".join(r["marks"])])
    widths = [max(len(str(x)) for x in col) for col in zip(head, *rows)] if rows else [len(h) for h in head]
    line = "  ".join(h.ljust(w) for h, w in zip(head, widths))
    out = [line, "  ".join("-" * w for w in widths)]
    for row in rows:
        out.append("  ".join(str(c).ljust(w) for c, w in zip(row, widths)).rstrip())
    return "\n".join(out)


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--algotrading", required=True, help="path of the algotrading checkout")
    parser.add_argument("--out", required=True, help="folder for the exports and summary")
    parser.add_argument("--strategies", default="all",
                        help="comma-separated class or file names, or all (default)")
    parser.add_argument("--folders", default="top,generated,ssrn,archived",
                        help="which parts of user_data/strategies to consider: "
                             "top, generated, ssrn, archived (default: all of them)")
    parser.add_argument("--pairs", default="BTC/USDT:USDT", help="comma-separated pairs")
    parser.add_argument("--timeframe",
                        help="the data timeframe (default 1h; with --grid the strategy's own)")
    parser.add_argument("--timerange", help="for example 20200101-")
    parser.add_argument("--include-archived", action="store_true",
                        help="run archived and quarantined strategies too (marked in the summary)")
    parser.add_argument("--jobs", type=int, default=2, help="processes at a time (default 2)")
    parser.add_argument("--timeout", type=int, default=900,
                        help="seconds allowed for one strategy and pair (default 900)")
    parser.add_argument("--lookahead-points", type=int, default=25)
    parser.add_argument("--grid", metavar="FILE",
                        help='JSON {"strategy": ..., "params": {"name": [values]}} : run every '
                             "combination of values (at most 64); replaces --strategies")
    return parser


def run(args):
    root = Path(args.algotrading).resolve()
    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    try:
        items = catalogue(root)
    except FileNotFoundError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    pairs = [p.strip() for p in args.pairs.split(",") if p.strip()]

    if args.grid:
        try:
            grid_name, grid_file, variants = load_grid(args.grid)
            item = grid_item(items, grid_name, grid_file)
        except GridError as error:
            print(f"error: {error}", file=sys.stderr)
            return 2
        chosen, missing = [item], []
        plans = [(item, pair, variant) for variant in variants for pair in pairs]
        summary_stem = "summary-grid"
    else:
        chosen, missing = select(items, args)
        plans = [(item, pair, None) for item in chosen for pair in pairs]
        summary_stem = "summary"
    # Variants of one strategy must not overwrite those of a namesake in another file.
    names = output_names(items if args.grid else chosen)

    results, jobs = [], []
    for name in missing:
        results.append({"strategy": name, "file": None, "folder": None, "archived": False,
                        "quarantined": False, "pair": "-", "timeframe": None,
                        "status": "failed", "signals": None, "lookahead": None,
                        "warmup": None, "output": None, "marks": [], "variant": None,
                        "reason": "not found in user_data/strategies"})
    for item, pair, variant in plans:
        result, cmd = plan(item, pair, args, root, out_dir, names, variant)
        out = result.pop("_out_path", None)
        results.append(result)
        if cmd is not None:
            jobs.append((result, cmd, out))

    print(f"{len(jobs)} exports to run, {len(results) - len(jobs)} decided without running "
          f"(jobs={args.jobs}, timeout={args.timeout}s)", flush=True)
    done = 0
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = [pool.submit(execute, r, cmd, out, args.timeout) for r, cmd, out in jobs]
        for future in as_completed(futures):
            r = future.result()
            done += 1
            label = f"{r['status']} {r['strategy']} {r['pair']} {r['timeframe']}"
            if r.get("variant") is not None:
                label += f" {variant_label(r['variant'])}"
            print(f"  {r['status']:8} {r['strategy']} {r['pair']} {r['timeframe']}"
                  f"{'' if r['reason'] is None else ': ' + r['reason']}", flush=True)
            print(f"PROGRESS {done}/{len(jobs)} {label}", flush=True)

    results.sort(key=lambda r: (r["strategy"], r["pair"], variant_label(r.get("variant")) or ""))
    counts = {s: sum(1 for r in results if r["status"] == s) for s in ("ok", "skipped", "failed")}
    summary = {
        "schema": BATCH_SCHEMA,
        "created": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "algotrading": str(root),
        "algotrading_revision": es.git_revision(root),
        "out": str(out_dir),
        "timeframe": args.timeframe or DEFAULT_TIMEFRAME,
        "timerange": args.timerange,
        "pairs": pairs,
        "folders": args.folders.split(","),
        "include_archived": args.include_archived,
        "lookahead_points": args.lookahead_points,
        "grid": args.grid,
        "counts": counts,
        "results": [{k: v for k, v in r.items() if not k.startswith("_")} for r in results],
    }
    (out_dir / f"{summary_stem}.json").write_text(json.dumps(summary, indent=1) + "\n",
                                                  encoding="utf-8")
    text = table(results)
    (out_dir / f"{summary_stem}.txt").write_text(text + "\n", encoding="utf-8")
    print()
    print(text)
    print()
    print(f"ok {counts['ok']}, skipped {counts['skipped']}, failed {counts['failed']} "
          f"-> {out_dir / (summary_stem + '.json')}")
    return 1 if counts["failed"] else 0


def on_sigterm(signum, frame):
    stop_children()
    raise SystemExit(143)


def main(argv=None):
    args = build_parser().parse_args(argv)
    if args.jobs < 1:
        print("error: --jobs must be at least 1", file=sys.stderr)
        return 2
    try:
        previous = signal.signal(signal.SIGTERM, on_sigterm)
    except ValueError:  # not in the main thread
        previous = None
    try:
        return run(args)
    finally:
        if previous is not None:
            signal.signal(signal.SIGTERM, previous)


if __name__ == "__main__":
    sys.exit(main())
