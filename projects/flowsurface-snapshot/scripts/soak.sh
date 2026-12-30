#!/usr/bin/env bash
# Deterministic acceptance soak harness for flowsurface.
#
# Usage:
#   scripts/soak.sh [minutes]
#   scripts/soak.sh [--minutes N] [--mode demo|replay|live-public]
#                   [--matrix list] [--fixture path] [--output-dir path]
#                   [--scripted] [--dry-run]
#
#   minutes          positive integer length per matrix cell (default 30)
#   FLOWSURFACE_BIN  optional path to an existing binary; skips the release build
#
# Modes keep evidence strictly separated under <output-dir>/<mode>/<config_id>/:
#   demo         -> DEMO         (offline synthetic workspace)
#   replay       -> Replay       (deterministic SHA-256-verified JSONL fixture)
#   live-public  -> LivePublicFeed (public exchange feed; never mixed with demo/replay)
#
# Default matrix runs all 4 configurations with the scripted (non-interactive) driver:
#   1pane-scanner-off, 1pane-scanner-on, multi-pane-scanner-off, multi-pane-scanner-on
#
# Exit codes from the app are preserved (aggregated worst-case across the matrix):
#   0  pass            every performance target was met
#   1  target missed   at least one performance target was missed
#   2  report failed   the perf report could not be written
#   3  not enough data the run did not collect enough input or frames to judge
#   other              the app crashed; its data dir is kept for the logs
# A run that ends without a report (window closed early, failed start) is not a
# result: the script exits with 65 and keeps the data dir.
#
# Script-level errors use 64 (bad usage), 65 (no report), and 66 (binary/fixture not found).

set -euo pipefail

readonly EXIT_USAGE=64
readonly EXIT_NO_REPORT=65
readonly EXIT_NO_BINARY=66
readonly REPORT_NAME="perf-report.json"
readonly DEFAULT_MATRIX="1pane-scanner-off,1pane-scanner-on,multi-pane-scanner-off,multi-pane-scanner-on"
readonly DEFAULT_FIXTURE="data/tests/fixtures/bybit_btcusdt_comparative.jsonl"
readonly DEFAULT_SEED="20260101"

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
  --minutes N          Positive integer duration per matrix cell (default: 30)
  --mode MODE          Evidence class: demo | replay | live-public (default: demo)
  --matrix LIST        Comma-separated configs from:
                         1pane-scanner-off,1pane-scanner-on,
                         multi-pane-scanner-off,multi-pane-scanner-on
                       (default: all 4 configs)
  --fixture PATH       Replay JSONL fixture (default for replay mode:
                         data/tests/fixtures/bybit_btcusdt_comparative.jsonl)
  --output-dir PATH    Root directory for separated evidence artifacts
                       (default: ./soak-evidence)
  --scripted           Use deterministic non-interactive scripted driver (default)
  --dry-run            Validate inputs, hash replay fixture, print matrix plan, exit 0
  -h, --help           Show this help message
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

exit_priority() {
    case "$1" in
        0) echo 0 ;;
        3) echo 1 ;;
        1) echo 2 ;;
        2) echo 3 ;;
        *) echo 4 ;;
    esac
}

sha256_file() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -- "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 -- "$file" | awk '{print $1}'
    else
        echo "error: neither sha256sum nor shasum is available to hash $file" >&2
        exit "$EXIT_NO_BINARY"
    fi
}

evidence_class_for_mode() {
    case "$1" in
        demo) echo "DEMO" ;;
        replay) echo "Replay" ;;
        live-public) echo "LivePublicFeed" ;;
        *)
            echo "error: invalid --mode '$1' (expected demo, replay, or live-public)" >&2
            exit "$EXIT_USAGE"
            ;;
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

config_panes() {
    case "$1" in
        1pane-scanner-off|1pane-scanner-on) echo "1pane" ;;
        multi-pane-scanner-off|multi-pane-scanner-on) echo "multi-pane" ;;
        *)
            echo "error: unknown matrix config '$1'" >&2
            exit "$EXIT_USAGE"
            ;;
    esac
}

config_scanner() {
    case "$1" in
        1pane-scanner-off|multi-pane-scanner-off) echo "off" ;;
        1pane-scanner-on|multi-pane-scanner-on) echo "on" ;;
        *)
            echo "error: unknown matrix config '$1'" >&2
            exit "$EXIT_USAGE"
            ;;
    esac
}

# ---- argument parsing -------------------------------------------------------

minutes=""
mode="demo"
matrix_raw="$DEFAULT_MATRIX"
fixture_arg=""
output_dir="$CALLER_DIR/soak-evidence"
driver="scripted"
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
            mode="$2"
            shift 2
            ;;
        --matrix)
            [ $# -ge 2 ] || { echo "error: --matrix requires a value" >&2; exit "$EXIT_USAGE"; }
            matrix_raw="$2"
            shift 2
            ;;
        --fixture)
            [ $# -ge 2 ] || { echo "error: --fixture requires a value" >&2; exit "$EXIT_USAGE"; }
            fixture_arg="$2"
            shift 2
            ;;
        --output-dir)
            [ $# -ge 2 ] || { echo "error: --output-dir requires a value" >&2; exit "$EXIT_USAGE"; }
            output_dir="$2"
            shift 2
            ;;
        --scripted)
            driver="scripted"
            shift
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
evidence_class="$(evidence_class_for_mode "$mode")"

case "$output_dir" in
    /*) ;;
    *) output_dir="$CALLER_DIR/$output_dir" ;;
esac

IFS=',' read -r -a MATRIX_CONFIGS <<< "$matrix_raw"
if [ "${#MATRIX_CONFIGS[@]}" -eq 0 ]; then
    echo "error: --matrix must contain at least one config" >&2
    exit "$EXIT_USAGE"
fi
for cfg in "${MATRIX_CONFIGS[@]}"; do
    _panes="$(config_panes "$cfg")"
    _scanner="$(config_scanner "$cfg")"
done

fixture_abs=""
fixture_sha256=""
if [ "$mode" = "replay" ]; then
    if [ -n "$fixture_arg" ]; then
        case "$fixture_arg" in
            /*) fixture_abs="$fixture_arg" ;;
            *) fixture_abs="$CALLER_DIR/$fixture_arg" ;;
        esac
    else
        fixture_abs="$PROJECT_DIR/$DEFAULT_FIXTURE"
    fi
    if [ ! -f "$fixture_abs" ]; then
        echo "error: replay fixture not found: $fixture_abs" >&2
        exit "$EXIT_NO_BINARY"
    fi
    fixture_sha256="$(sha256_file "$fixture_abs")"
elif [ -n "$fixture_arg" ]; then
    echo "error: --fixture is only valid with --mode replay (keeps DEMO, Replay, and LivePublicFeed evidence separate)" >&2
    exit "$EXIT_USAGE"
fi

# Strictly separated root for this evidence class only.
MODE_EVIDENCE_DIR="$output_dir/$mode"

# ---- dry-run plan -----------------------------------------------------------

if [ "$dry_run" -eq 1 ]; then
    echo "Soak dry-run plan:"
    echo "  evidence_class: $evidence_class"
    echo "  mode:           $mode"
    echo "  driver:         $driver (non-interactive deterministic)"
    echo "  seed:           $DEFAULT_SEED"
    echo "  minutes/cell:   $minutes (${soak_secs}s)"
    echo "  evidence_dir:   $MODE_EVIDENCE_DIR"
    if [ "$mode" = "replay" ]; then
        echo "  fixture:        $fixture_abs"
        echo "  fixture_sha256: $fixture_sha256"
    fi
    echo "  matrix (${#MATRIX_CONFIGS[@]} configs):"
    for cfg in "${MATRIX_CONFIGS[@]}"; do
        echo "    - $cfg (panes=$(config_panes "$cfg"), scanner=$(config_scanner "$cfg")) -> $MODE_EVIDENCE_DIR/$cfg/"
    done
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

# ---- run matrix -------------------------------------------------------------

mkdir -p -- "$MODE_EVIDENCE_DIR"

worst_code=0
worst_prio=0
summary_entries=()

for cfg in "${MATRIX_CONFIGS[@]}"; do
    panes="$(config_panes "$cfg")"
    scanner="$(config_scanner "$cfg")"
    cell_dir="$MODE_EVIDENCE_DIR/$cfg"
    mkdir -p -- "$cell_dir"

    data_dir="$(mktemp -d "${TMPDIR:-/tmp}/flowsurface-soak-${mode}-${cfg}.XXXXXX")"
    DATA_DIRS+=("$data_dir")

    echo
    echo "Soak cell: evidence=$evidence_class config=$cfg panes=$panes scanner=$scanner driver=$driver duration=${minutes}m (${soak_secs}s)"
    echo "Data dir:  $data_dir"
    echo "Evidence:  $cell_dir"
    if [ "$mode" = "replay" ]; then
        echo "Fixture:   $fixture_abs (sha256=$fixture_sha256)"
    fi

    code=0
    if [ "$mode" = "replay" ]; then
        FLOWSURFACE_DATA_PATH="$data_dir" \
        FLOWSURFACE_SOAK_SECS="$soak_secs" \
        FLOWSURFACE_SOAK_DRIVER="$driver" \
        FLOWSURFACE_SOAK_MODE="$mode" \
        FLOWSURFACE_SOAK_EVIDENCE_CLASS="$evidence_class" \
        FLOWSURFACE_SOAK_CONFIG="$cfg" \
        FLOWSURFACE_SOAK_PANES="$panes" \
        FLOWSURFACE_SOAK_SCANNER="$scanner" \
        FLOWSURFACE_SOAK_SEED="$DEFAULT_SEED" \
        FLOWSURFACE_SOAK_FIXTURE="$fixture_abs" \
        FLOWSURFACE_SOAK_FIXTURE_SHA256="$fixture_sha256" \
            "$BIN" || code=$?
    else
        FLOWSURFACE_DATA_PATH="$data_dir" \
        FLOWSURFACE_SOAK_SECS="$soak_secs" \
        FLOWSURFACE_SOAK_DRIVER="$driver" \
        FLOWSURFACE_SOAK_MODE="$mode" \
        FLOWSURFACE_SOAK_EVIDENCE_CLASS="$evidence_class" \
        FLOWSURFACE_SOAK_CONFIG="$cfg" \
        FLOWSURFACE_SOAK_PANES="$panes" \
        FLOWSURFACE_SOAK_SCANNER="$scanner" \
        FLOWSURFACE_SOAK_SEED="$DEFAULT_SEED" \
            "$BIN" || code=$?
    fi

    status_label="$(describe_exit_code "$code")"
    report_copied="false"
    report_src="$data_dir/$REPORT_NAME"

    case "$code" in
        0|1|3)
            if [ -f "$report_src" ]; then
                cp -- "$report_src" "$cell_dir/$REPORT_NAME"
                report_copied="true"
                # Keep top-level copy only for single-cell backwards compatibility.
                if [ "${#MATRIX_CONFIGS[@]}" -eq 1 ]; then
                    cp -- "$report_src" "$CALLER_DIR/$REPORT_NAME"
                fi
                echo "Perf report written to $cell_dir/$REPORT_NAME:"
                cat -- "$cell_dir/$REPORT_NAME"
                echo
            else
                KEEP_DATA=1
                code="$EXIT_NO_REPORT"
                status_label="incomplete run: app exited without writing $REPORT_NAME"
                echo "Incomplete run for $cfg: no report written. Data kept at: $data_dir" >&2
            fi
            ;;
        2)
            KEEP_DATA=1
            echo "Report write failed for $cfg (exit code 2). Data kept at: $data_dir" >&2
            ;;
        *)
            KEEP_DATA=1
            echo "The app crashed for $cfg with exit code $code. Data kept at: $data_dir" >&2
            ;;
    esac

    if [ "$mode" = "replay" ]; then
        fixture_json="\"$fixture_abs\""
        fixture_sha_json="\"$fixture_sha256\""
    else
        fixture_json="null"
        fixture_sha_json="null"
    fi

    manifest_path="$cell_dir/run-manifest.json"
    cat > "$manifest_path" <<EOF
{
  "evidence_class": "$evidence_class",
  "mode": "$mode",
  "config_id": "$cfg",
  "panes": "$panes",
  "scanner": "$scanner",
  "driver": "$driver",
  "seed": $DEFAULT_SEED,
  "soak_secs": $soak_secs,
  "fixture_path": $fixture_json,
  "fixture_sha256": $fixture_sha_json,
  "report_present": $report_copied,
  "exit_code": $code,
  "status": "$status_label"
}
EOF
    summary_entries+=("    {\"config_id\": \"$cfg\", \"panes\": \"$panes\", \"scanner\": \"$scanner\", \"exit_code\": $code, \"report_present\": $report_copied, \"manifest\": \"$manifest_path\"}")

    echo "Cell $cfg exit code $code: $status_label"
    prio="$(exit_priority "$code")"
    if [ "$prio" -gt "$worst_prio" ]; then
        worst_prio="$prio"
        worst_code="$code"
    fi
done

# ---- isolated per-mode matrix summary ---------------------------------------

summary_path="$MODE_EVIDENCE_DIR/matrix-summary.json"
{
    echo "{"
    echo "  \"evidence_class\": \"$evidence_class\","
    echo "  \"mode\": \"$mode\","
    echo "  \"driver\": \"$driver\","
    echo "  \"seed\": $DEFAULT_SEED,"
    echo "  \"soak_secs_per_cell\": $soak_secs,"
    if [ "$mode" = "replay" ]; then
        echo "  \"fixture_path\": \"$fixture_abs\","
        echo "  \"fixture_sha256\": \"$fixture_sha256\","
    else
        echo "  \"fixture_path\": null,"
        echo "  \"fixture_sha256\": null,"
    fi
    echo "  \"overall_exit_code\": $worst_code,"
    echo "  \"cells\": ["
    last_idx=$((${#summary_entries[@]} - 1))
    for i in "${!summary_entries[@]}"; do
        if [ "$i" -lt "$last_idx" ]; then
            echo "${summary_entries[$i]},"
        else
            echo "${summary_entries[$i]}"
        fi
    done
    echo "  ]"
    echo "}"
} > "$summary_path"

echo
echo "Matrix summary ($evidence_class) written to $summary_path"
echo "Overall exit code $worst_code: $(describe_exit_code "$worst_code")"
exit "$worst_code"
