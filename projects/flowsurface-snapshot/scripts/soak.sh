#!/usr/bin/env bash
# Soak harness for flowsurface: one demo run, evidence under <output-dir>/demo/.
#
# Usage:
#   scripts/soak.sh [minutes] [--mode demo] [--output-dir path] [--dry-run]
#
#   minutes          positive integer run length in minutes (default 30)
#   FLOWSURFACE_BIN  optional path to an existing binary; skips the release build
#
# Only demo runs today: the app can only open the demo workspace. Other modes,
# --matrix and --fixture exit 64 until the app can run them.
#
# The evidence class comes only from the app's report: run_context.feed_source
# must be "demo", which makes the manifest DEMO. Any other value, or a report
# without it, exits 67; the evidence folder is then renamed to <demo>-INVALID.
#
# Exit codes from the app are preserved:
#   0  pass            every performance target was met
#   1  target missed   at least one performance target was missed
#   2  report failed   the perf report could not be written
#   3  not enough data the run did not collect enough input or frames to judge
#   other              the app crashed; its data dir is kept for the logs
# Script-level errors:
#   64 bad usage, 65 no report (data dir kept), 66 binary not found,
#   67 report does not match a demo run (evidence renamed to -INVALID).

set -euo pipefail

readonly EXIT_USAGE=64
readonly EXIT_NO_REPORT=65
readonly EXIT_NO_BINARY=66
readonly EXIT_INVALID_EVIDENCE=67
readonly REPORT_NAME="perf-report.json"
readonly MODE="demo"
readonly NOT_WIRED="is not wired to the app yet; only demo runs today"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
CALLER_DIR="$PWD"

DATA_DIRS=()
KEEP_DATA=0

cleanup() {
    if [ "$KEEP_DATA" -eq 0 ]; then
        for dir in "${DATA_DIRS[@]:-}"; do
            if [ -n "$dir" ] && [ -d "$dir" ]; then
                rm -rf -- "$dir"
            fi
        done
    fi
}
trap cleanup EXIT

usage() {
    cat <<'EOF'
Usage: scripts/soak.sh [minutes] [options]

Options:
  --minutes N          Positive integer run length in minutes (default: 30)
  --mode demo          Evidence class; only demo runs today (default: demo)
  --output-dir PATH    Root for evidence; the run is written to PATH/demo
                       (default: ./soak-evidence)
  --dry-run            Validate inputs, print the plan, exit 0
  -h, --help           Show this help message

Environment:
  FLOWSURFACE_BIN      Existing binary to run; skips the release build
EOF
}

describe_exit_code() {
    case "$1" in
        0) echo "pass: every performance target was met" ;;
        1) echo "target missed: at least one performance target was missed" ;;
        2) echo "report failed: the perf report could not be written" ;;
        3) echo "not enough data: the run did not collect enough input or frames to judge" ;;
        *) echo "crash: the app exited with code $1" ;;
    esac
}

validate_positive_minutes() {
    local raw="$1"
    case "$raw" in
        ''|*[!0-9]*)
            echo "error: minutes must be a positive integer, got '$raw'" >&2
            exit "$EXIT_USAGE"
            ;;
    esac
    if [ "$((10#$raw))" -le 0 ]; then
        echo "error: minutes must be a positive integer, got '$raw'" >&2
        exit "$EXIT_USAGE"
    fi
    echo "$((10#$raw))"
}

# Prints run_context.feed_source from the report, or nothing when it is absent.
read_feed_source() {
    local value
    value="$(sed -n 's/^[[:space:]]*"feed_source": "\([^"]*\)".*/\1/p' "$1" 2>/dev/null || true)"
    printf '%s\n' "${value%%$'\n'*}"
}

write_manifest() {
    local path="$1" feed_json="null"
    if [ -n "$feed_source" ]; then
        feed_json="\"$feed_source\""
    fi
    cat > "$path" <<EOF
{
  "evidence_class": "$evidence_class",
  "mode": "$MODE",
  "feed_source": $feed_json,
  "soak_secs": $soak_secs,
  "report_present": $report_present,
  "app_exit_code": $code,
  "exit_code": $final_code,
  "status": "$status"
}
EOF
}

# Renames the evidence folder to <demo>-<suffix>, or <demo>-<suffix>-2, -3 ...
# when that name is taken. Nothing is deleted.
move_aside() {
    local base="${EVIDENCE_DIR}-$1" n=2
    local target="$base"
    while [ -e "$target" ]; do
        target="$base-$n"
        n=$((n + 1))
    done
    mv -- "$EVIDENCE_DIR" "$target"
    echo "Evidence renamed to $target" >&2
}

# ---- argument parsing -------------------------------------------------------

minutes=""
output_dir="$CALLER_DIR/soak-evidence"
dry_run=0

while [ $# -gt 0 ]; do
    case "$1" in
        --minutes)
            [ $# -ge 2 ] || { echo "error: --minutes requires a value" >&2; exit "$EXIT_USAGE"; }
            minutes="$2"
            shift 2
            ;;
        --mode)
            [ $# -ge 2 ] || { echo "error: --mode requires a value" >&2; exit "$EXIT_USAGE"; }
            if [ "$2" != "$MODE" ]; then
                echo "error: mode '$2' $NOT_WIRED" >&2
                exit "$EXIT_USAGE"
            fi
            shift 2
            ;;
        --matrix|--fixture)
            echo "error: $1 $NOT_WIRED" >&2
            exit "$EXIT_USAGE"
            ;;
        --output-dir)
            [ $# -ge 2 ] || { echo "error: --output-dir requires a value" >&2; exit "$EXIT_USAGE"; }
            output_dir="$2"
            shift 2
            ;;
        --dry-run)
            dry_run=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "error: unknown option '$1'" >&2
            usage >&2
            exit "$EXIT_USAGE"
            ;;
        *)
            if [ -z "$minutes" ]; then
                minutes="$1"
                shift
            else
                echo "error: unexpected positional argument '$1'" >&2
                usage >&2
                exit "$EXIT_USAGE"
            fi
            ;;
    esac
done

minutes="${minutes:-30}"
minutes="$(validate_positive_minutes "$minutes")"
soak_secs=$((minutes * 60))

case "$output_dir" in
    /*) ;;
    *) output_dir="$CALLER_DIR/$output_dir" ;;
esac
EVIDENCE_DIR="$output_dir/$MODE"

# ---- dry-run plan -----------------------------------------------------------

if [ "$dry_run" -eq 1 ]; then
    echo "Soak dry-run plan:"
    echo "  mode:           $MODE (evidence_class DEMO)"
    echo "  minutes:        $minutes (${soak_secs}s)"
    echo "  evidence_dir:   $EVIDENCE_DIR"
    exit 0
fi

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

# Evidence of an earlier run stays, but never next to this run's manifest.
if [ -e "$EVIDENCE_DIR" ]; then
    move_aside previous
fi
mkdir -p -- "$EVIDENCE_DIR"
data_dir="$(mktemp -d "${TMPDIR:-/tmp}/flowsurface-soak-$MODE.XXXXXX")"
DATA_DIRS+=("$data_dir")

echo
echo "Soak run: evidence=DEMO mode=$MODE duration=${minutes}m (${soak_secs}s)"
echo "Data dir: $data_dir"
echo "Evidence: $EVIDENCE_DIR"

code=0
FLOWSURFACE_DATA_PATH="$data_dir" \
FLOWSURFACE_SOAK_SECS="$soak_secs" \
FLOWSURFACE_SOAK_MODE="$MODE" \
    "$BIN" || code=$?

# ---- judge the evidence -----------------------------------------------------

report_src="$data_dir/$REPORT_NAME"
report_present="false"
feed_source=""
evidence_class="NONE"
final_code="$code"
status="$(describe_exit_code "$code")"

case "$code" in
    0|1|3)
        if [ -f "$report_src" ]; then
            report_present="true"
            cp -- "$report_src" "$EVIDENCE_DIR/$REPORT_NAME"
            feed_source="$(read_feed_source "$report_src")"
            if [ "$feed_source" = "demo" ]; then
                evidence_class="DEMO"
                echo "Perf report written to $EVIDENCE_DIR/$REPORT_NAME:"
                cat -- "$EVIDENCE_DIR/$REPORT_NAME"
                echo
            else
                evidence_class="INVALID"
                final_code="$EXIT_INVALID_EVIDENCE"
                status="invalid: report feed_source is '${feed_source:-missing}', not demo"
                KEEP_DATA=1
                echo "error: $status" >&2
            fi
        else
            KEEP_DATA=1
            final_code="$EXIT_NO_REPORT"
            status="incomplete run: app exited without writing $REPORT_NAME"
            echo "Incomplete run: no report written. Data kept at: $data_dir" >&2
        fi
        ;;
    2)
        KEEP_DATA=1
        echo "Report write failed (exit code 2). Data kept at: $data_dir" >&2
        ;;
    *)
        KEEP_DATA=1
        echo "The app crashed with exit code $code. Data kept at: $data_dir" >&2
        ;;
esac

write_manifest "$EVIDENCE_DIR/run-manifest.json"

if [ "$evidence_class" = "INVALID" ]; then
    move_aside INVALID
fi

echo "Result $final_code: $status"
exit "$final_code"
