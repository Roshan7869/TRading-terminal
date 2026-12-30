# FlowSurface: remaining execution after Recovery 03

Source checkpoint `78e65acede2415c4a4de65c1a73fd1111f02f2de`. This is a review branch, not a release. The [queue](queue.json) preserves the 32 task IDs, dependencies, proposed owners, workspace-relative paths and hashes of 87 planning inputs. Numeric IDs are specification groups, not GitHub PR numbers. Earlier [planning cards](../README.md) remain reference material. Checkpoint means historical evidence, not unconditional approval for a new build.

## Start here: FEEDS and LEGACY in parallel

Recovery 03 recorded 1,565 Rust passes, six ignored, successful build, formatting, strict lint and alternate-channel checks. The 85 Python passes belong to Recovery 02. Neither the Bybit reconnect run nor the test totals resolve these review findings. In `projects/flowsurface-snapshot/src/screen/dashboard/pane/`:

1. In `state.rs`, `content/scanner.rs` and `content/kline.rs`, stall stream A while B advances three bars. Retain B raw bars or reconcile from its last stored anchor. Compare both stored series against an uninterrupted run, including external timeframes.
2. During partial repair, count study and alert evaluations. Require zero publication from incomplete inputs; resume only after every required interval is present. Deliver delayed REST pages and a repeated boundary event to rule out stale overwrites.
3. Overlap trade and candle gaps, clear them in each order, then repeat a disconnect. Each cause must remain visible until independently repaired. A depth snapshot cannot reconcile missing trades.

LEGACY starts from 1 verified, 7 changed and 219 blocked cards. Blocked means insufficient evidence, not a proven defect. Record a positive and negative fixture per requirement group and map results back to each affected card.

## Dispatch and rollback

Work on the lowest ready phase, except parallel LEGACY verification. Use at most four workers, two disjoint writers and one Cargo build group with two jobs. Freeze the patch and fixtures. Two fresh reviewers check requirements and counterexamples. Missing evidence blocks promotion. On failure quarantine the patch, return to the last accepted isolated tree and reopen dependents. Never reset a user checkout. Recheck PIN, PARITY and CHECKS after repairs. Confirm the normal launcher selects the exact executable before testing BTC/ETH switching, 1m/5m, zoom, rollover, reconnect and profile restoration. Paper orders only.

Run from the Rust workspace: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, `cargo test --locked -p flowsurface-exchange --lib --features unbounded-channel`, `cargo build --locked`, `python -m pytest scripts/algotrading/tests -q`. Record exit codes, matched tests, skips and executable hashes. Require remote checks before promotion.

## P0 — Recovery and integration

- **PIN** (checkpoint; after baseline): Compare the source commit and candidate manifest, including fixtures. Record the rebuilt executable hash and toolchain.
- **PARITY** (checkpoint; after PIN): Capture the actual chart series before painting and compare 20 closed Bybit BTCUSDT 1m bars to independent raw data. Exact timestamp, tick OHLC and normalized quantity match. Archive raw responses, both tables and zero-difference report.
- **FEEDS** (open; after PIN): Inject timeouts, valid empty pages, overlap and reconnect. Verify bounded retry, no stale overwrite, accurate status and no duplicates. Record separate live results by venue.
- **CHECKS** (checkpoint; after PIN): Repeat locked workspace tests, strict Clippy, alternate channel, formatting, build and Python bridge on every changed candidate. Track ignored tests under STRESS.
- **INTEGRATE** (waiting; after PARITY, FEEDS, CHECKS): Require FEEDS sign-off, renewed parity and checks, then review the branch against current main. Preserve local changes, verify the integrated build and compare file hashes.
- **LAUNCH** (waiting; after INTEGRATE): Resolve shell and desktop entry to the accepted build. Respect explicit overrides. Confirm launch from a fresh shell and desktop, default chart access and intentional Demo layout retention.
- **GUI** (waiting; after LAUNCH): Repeat full journey on integrated executable, including saved selection after a normal close. Match exact series and preserve fixture evidence.

## P1 — Order flow and replay

- **DOM** (waiting; after GUI): TradeBuffer: contiguous 5,7,6,6 yields 5,6,7 once; split at 64 ranges; no false recovery on book snapshot. Compare tape and ladder totals
- **01** (waiting; after GUI): Replay fills equal across speeds and repeated tied seeks
- **05** (waiting; after GUI): NY Auction sessions reset once across both DST boundaries
- **04** (waiting; after DOM): Adaptive big trades: no warm-up spike or future influence
- **06** (waiting; after 01, 05, DOM, 04): Heatmap behind candles: full width jump clears stale columns, gaps unknown
- **07** (waiting; after 06): Walls and iceberg candidates reset on gaps, no inferred order identity
- **13** (waiting; after 04, 07): Added/pulled rings distinguish executions from cancellations
- **R1** (waiting; after 13, DOM, 01, 05, 06, 04, 07): Repeat GUI with overlays on/off; identical closed bars and aligned cursor

## P2 — Chart analytics and venues

- **03** (waiting; after R1): Footprint hover/strip: buy 7 sell 3 yields total 10 delta 4 across zoom
- **14** (waiting; after R1): Size CVD tiers sum to classified delta; count boundaries once
- **15** (waiting; after 14): Normalize venue units and disclose missing venues
- **16** (waiting; after 15): Deduplicate liquidation marks by venue; reject wrong symbol
- **10** (waiting; after 16, 03): Finish alerts; no reconnect duplicates or replay live notifications

## P3 — Paper execution and research

- **02** (waiting; after 10, 05): Fee-aware ticket sizing; symbol switch invalidates stale ticket
- **08** (waiting; after 02): Risk grade never bypasses limits; test rollover
- **09** (waiting; after 08): Paper chart orders: cancel twice without second fill
- **11** (waiting; after 09, 01): Replay partial depth exhaustion without liquidity reuse
- **12** (waiting; after 11): Proof report: same ledger on rerun, gaps invalidate proof
- **17** (waiting; after 12, 07): Shadow log prefix invariant; no submission side effects

## P4 — Release qualification

- **LEGACY** (open; after PIN): Reconcile every legacy card against current source and named evidence. Resolve required gaps in their owning phase. No required blocked or pending cards at release.
- **RELEASE** (waiting; after 17, LEGACY): Build locked release, run the full workspace and Python bridge suites, archive executable hash and environment.
- **STRESS** (waiting; after RELEASE): Run all six identified ignored checks explicitly in their respective crates. Record timings, calibration and failures.
- **BENCH** (waiting; after STRESS): Three paired runs and 12 thirty-minute scenarios on target hardware. Record every threshold and baseline delta.
- **SOAK** (waiting; after BENCH): Eight-hour continuous soak using the same release binary. Check memory trend, latency, gaps, crash logs and ledger reconciliation.
- **SHIP** (waiting; after SOAK): Archive evidence, rehearse rollback and collect both independent release reviews. Astra signs off only on the measured scope.

Proposed release thresholds: ≥30 FPS under recorded load, input and event-to-display p95 below 100 ms, RSS below 2.5 GB. Compare three paired runs on identical hardware, viewport and trace. Reject crashes, silent gaps or unexplained ledger drift.
