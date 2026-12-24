#!/usr/bin/env bash
# Acceptance soak run for flowsurface.
#
# Usage: scripts/soak.sh [minutes]
#
#   minutes          positive integer length of the run (default 30)
#   FLOWSURFACE_BIN  optional path to an existing binary; skips the release build
#
# The app opens an offline demo workspace itself, runs for the requested time
# and exits on its own. Its exit code is passed through unchanged:
#   0  pass            every performance target was met
#   1  target missed   at least one performance target was missed
#   2  report failed   the perf report could not be written
#   3  not enough data the run did not collect enough input or frames to judge
#   other              the app crashed; its data dir is kept for the logs
# A run that ends without a report (window closed early, failed start) is not a
# result: the script exits with 65 and keeps the data dir.
#
# Script-level errors use 64 (bad usage), 65 (no report) and 66 (binary not found), which the
# app never returns.

set -euo pipefail

readonly EXIT_USAGE=64
readonly EXIT_NO_REPORT=65
readonly EXIT_NO_BINARY=66
readonly REPORT_NAME="perf-report.json"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
CALLER_DIR="$PWD"

DATA_DIR=""
KEEP_DATA=0

cleanup() {
    if [ "$KEEP_DATA" -eq 0 ] && [ -n "$DATA_DIR" ] && [ -d "$DATA_DIR" ]; then
        rm -rf -- "$DATA_DIR"
    fi
}
trap cleanup EXIT

describe_exit_code() {
    case "$1" in
        0) echo "pass: every performance target was met" ;;
        1) echo "target missed: at least one performance target was missed" ;;
        2) echo "report failed: the perf report could not be written" ;;
        3) echo "not enough data: the run did not collect enough input or frames to judge" ;;
        *) echo "crash: the app exited with code $1" ;;
    esac
}

# ---- argument validation ----------------------------------------------------

minutes="${1-30}"
case "$minutes" in
    ''|*[!0-9]*)
        echo "error: minutes must be a positive integer, got '$minutes'" >&2
        echo "usage: $0 [minutes]" >&2
        exit "$EXIT_USAGE"
        ;;
esac
if [ "$((10#$minutes))" -le 0 ]; then
    echo "error: minutes must be a positive integer, got '$minutes'" >&2
    echo "usage: $0 [minutes]" >&2
    exit "$EXIT_USAGE"
fi
minutes=$((10#$minutes))
soak_secs=$((minutes * 60))

# ---- binary -----------------------------------------------------------------

if [ -n "${FLOWSURFACE_BIN:-}" ]; then
    BIN="$FLOWSURFACE_BIN"
    case "$BIN" in
        /*) ;;
        *) BIN="$CALLER_DIR/$BIN" ;;
    esac
    if [ ! -f "$BIN" ] || [ ! -x "$BIN" ]; then
        echo "error: FLOWSURFACE_BIN does not point to an executable file: $BIN" >&2
        exit "$EXIT_NO_BINARY"
    fi
    echo "Using binary from FLOWSURFACE_BIN: $BIN"
else
    echo "Building release binary (cargo build --release --locked)..."
    (cd -- "$PROJECT_DIR" && cargo build --release --locked)
    BIN="$PROJECT_DIR/target/release/flowsurface"
    if [ ! -x "$BIN" ]; then
        echo "error: build finished but no binary was found at $BIN" >&2
        exit "$EXIT_NO_BINARY"
    fi
fi

# ---- run --------------------------------------------------------------------

DATA_DIR="$(mktemp -d "${TMPDIR:-/tmp}/flowsurface-soak.XXXXXX")"

echo
echo "Soak run: ${minutes} minute(s) using data dir $DATA_DIR"
echo "While it runs, MOVE THE MOUSE, SCROLL and ZOOM the charts."
echo "Input-to-paint needs at least 100 inputs, otherwise the run cannot pass."
echo

code=0
FLOWSURFACE_DATA_PATH="$DATA_DIR" \
FLOWSURFACE_SOAK_SECS="$soak_secs" \
    "$BIN" || code=$?

# ---- classify and collect ---------------------------------------------------

case "$code" in
    0|1|2|3) ;;
    *)
        KEEP_DATA=1
        echo "The app crashed with exit code $code."
        echo "Logs and data are kept at: $DATA_DIR"
        exit "$code"
        ;;
esac

report="$DATA_DIR/$REPORT_NAME"
if [ -f "$report" ]; then
    cp -- "$report" "$CALLER_DIR/$REPORT_NAME"
    echo
    echo "Perf report written to $CALLER_DIR/$REPORT_NAME:"
    cat -- "$CALLER_DIR/$REPORT_NAME"
    echo
else
    KEEP_DATA=1
    echo "Incomplete run: the app exited with code $code without a report." >&2
    echo "Logs and data are kept at: $DATA_DIR" >&2
    exit "$EXIT_NO_REPORT"
fi

echo "Exit code $code: $(describe_exit_code "$code")"
exit "$code"
