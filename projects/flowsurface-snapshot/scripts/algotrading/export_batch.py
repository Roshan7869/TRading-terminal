#!/usr/bin/env python3
"""Export signals for many strategies and pairs, with one summary.

Runs export_signals.py as a separate process for each strategy and pair, a few at
a time (--jobs, default 2). A failure is recorded and the run carries on. An output
whose fingerprint still matches the strategy, its helper files, its params and the
candle files is skipped. Nothing here imports strategy code.

Writes into --out: one .jsonl per strategy and pair, summary.json and summary.txt.
"""

import argparse
import json
import os
import re
import signal
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import export_signals as es  # noqa: E402
from list_strategies import catalogue  # noqa: E402

BATCH_SCHEMA = "flowsurface-signals-batch-v1"
FOLDERS = ("top", "generated", "ssrn", "archived")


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
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, start_new_session=True)
    try:
        _, err = proc.communicate(timeout=timeout)
        return proc.returncode, err or "", False
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        _, err = proc.communicate()
        return None, err or "", True


def failure_reason(err):
    lines = [line.strip() for line in err.splitlines() if line.strip()]
    for line in reversed(lines):
        if line.startswith("error: "):
            return line[len("error: "):]
    return lines[-1] if lines else "exporter exited without a message"


def plan(item, pair, args, root, out_dir, names):
    """Decide what to do for one strategy and pair. Returns a result dict, or a job."""
    result = {"strategy": item["name"], "file": item["file"], "folder": folder_of(item),
              "archived": item["archived"], "quarantined": item["quarantined"],
              "pair": pair, "timeframe": None, "status": None, "signals": None,
              "lookahead": None, "warmup": None, "reason": None, "output": None,
              "marks": marks_of(item, folder_of(item))}
    if item["archived"] and not args.include_archived:
        result.update(status="skipped", reason="archived; pass --include-archived to run it")
        return result, None
    native = item["timeframe"]
    if native is None:
        result.update(status="skipped", reason="timeframe is set in code, not as a plain value; "
                                               "run it alone with export_signals.py")
        return result, None
    run_tf = native
    if native != args.timeframe and es.CandleStore(root, native)._file(pair, native) is None:
        result.update(timeframe=native,
                      status="skipped",
                      reason=f"native timeframe {native} differs from {args.timeframe} and "
                             f"there is no {native} candle file for {pair}")
        return result, None
    result["timeframe"] = run_tf
    stem = names[item["file"]]
    out = out_dir / f"{stem}__{slug(pair)}__{run_tf}.jsonl"
    result["output"] = out.name
    strategy_file = Path(root) / "user_data" / "strategies" / item["file"]
    fp = es.fingerprint(root, strategy_file, item["name"], pair, run_tf,
                        args.timerange, args.lookahead_points)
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


def table(results):
    head = ["Strategy", "Pair", "TF", "Signals", "Look-ahead", "Status / reason", "Marks"]
    rows = []
    for r in results:
        status = r["status"] if r["status"] != "ok" else "ok"
        text = status if not r["reason"] else f"{status}: {r['reason']}"
        rows.append([r["strategy"], r["pair"], r["timeframe"] or "-",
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
    parser.add_argument("--timeframe", default="1h", help="the data timeframe (default 1h)")
    parser.add_argument("--timerange", help="for example 20200101-")
    parser.add_argument("--include-archived", action="store_true",
                        help="run archived and quarantined strategies too (marked in the summary)")
    parser.add_argument("--jobs", type=int, default=2, help="processes at a time (default 2)")
    parser.add_argument("--timeout", type=int, default=900,
                        help="seconds allowed for one strategy and pair (default 900)")
    parser.add_argument("--lookahead-points", type=int, default=25)
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    if args.jobs < 1:
        print("error: --jobs must be at least 1", file=sys.stderr)
        return 2
    root = Path(args.algotrading).resolve()
    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    try:
        items = catalogue(root)
    except FileNotFoundError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    chosen, missing = select(items, args)
    pairs = [p.strip() for p in args.pairs.split(",") if p.strip()]
    names = output_names(chosen)

    results, jobs = [], []
    for name in missing:
        results.append({"strategy": name, "file": None, "folder": None, "archived": False,
                        "quarantined": False, "pair": "-", "timeframe": None,
                        "status": "failed", "signals": None, "lookahead": None,
                        "warmup": None, "output": None, "marks": [],
                        "reason": "not found in user_data/strategies"})
    for item in chosen:
        for pair in pairs:
            result, cmd = plan(item, pair, args, root, out_dir, names)
            results.append(result)
            if cmd is not None:
                jobs.append((result, cmd, out_dir / result["output"]))

    print(f"{len(jobs)} exports to run, {len(results) - len(jobs)} decided without running "
          f"(jobs={args.jobs}, timeout={args.timeout}s)", flush=True)
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = [pool.submit(execute, r, cmd, out, args.timeout) for r, cmd, out in jobs]
        for future in futures:
            r = future.result()
            print(f"  {r['status']:8} {r['strategy']} {r['pair']} {r['timeframe']}"
                  f"{'' if r['reason'] is None else ': ' + r['reason']}", flush=True)

    results.sort(key=lambda r: (r["strategy"], r["pair"]))
    counts = {s: sum(1 for r in results if r["status"] == s) for s in ("ok", "skipped", "failed")}
    summary = {
        "schema": BATCH_SCHEMA,
        "created": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "algotrading": str(root),
        "algotrading_revision": es.git_revision(root),
        "out": str(out_dir),
        "timeframe": args.timeframe,
        "timerange": args.timerange,
        "pairs": pairs,
        "folders": args.folders.split(","),
        "include_archived": args.include_archived,
        "lookahead_points": args.lookahead_points,
        "counts": counts,
        "results": results,
    }
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=1) + "\n", encoding="utf-8")
    text = table(results)
    (out_dir / "summary.txt").write_text(text + "\n", encoding="utf-8")
    print()
    print(text)
    print()
    print(f"ok {counts['ok']}, skipped {counts['skipped']}, failed {counts['failed']} "
          f"-> {out_dir / 'summary.json'}")
    return 1 if counts["failed"] else 0


if __name__ == "__main__":
    sys.exit(main())
