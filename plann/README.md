# FlowSurface optimization implementation plan

> **Re-Baseline Notice**
>
> This `plann/` bundle was originally generated against commit `23e1d56` (`95560b77665e191c6d07ea5e46db0b202e24b561` → `23e1d56bd76aa54af2be12736357f53d07b58ab7`). Since then:
>
> - **PR `#16` (`aab2673`)** repaired `main` after the PR `#9` merge (including resolving the `src/screen/dashboard.rs` merge-conflict markers cited in `A01`).
> - **PR `#17` (`09083fa`)** landed fixes for heatmap rows, footprint ratio ties, and late trades.
> - **Waves 0–4 (P0–P1 hardening)** have landed or superseded items across `A01`–`A04` and `A10` (plus hardening across CI checks in `.github/workflows/checks.yml`, stream recovery, orderflow/footprint, heatmap, DOM/tape, paper ledger, worker approvals, research checks, and the deterministic soak harness in `projects/flowsurface-snapshot/scripts/soak.sh`).
>
> Treat the `.obj` cards and workstream descriptions below as a historical baseline and audit checklist against current `main` (`09083fa` + Wave 0–4 changes) — do **not** apply them verbatim against `23e1d56`.
>
> ### `M6.4` Rollback Rehearsal Checklist
>
> Rehearse rollback on a copy in reverse dependency order before signing off `M6.4`:
>
> 1. **Disable the new preset** so the workspace no longer activates the updated configuration.
> 2. **Restore the saved layout copy** and confirm panes load cleanly without error.
> 3. **Retain versioned raw recordings and ledgers read-only** (never delete, truncate, or rewrite raw recordings or paper/event journals).
> 4. Archive the rehearsal result alongside the pinned revision, commands, raw measurements, `1366x768` / `1920x1080` screenshots, failing-fixture reruns, and independent reviewer verdict (keeping `DEMO`, `Replay`, and `LivePublicFeed` evidence strictly separated).

Source: `95560b77665e191c6d07ea5e46db0b202e24b561` → `23e1d56bd76aa54af2be12736357f53d07b58ab7`. Inventory: 226 changed paths plus depth_grid.rs. JSON .obj cards specify path, status, action, source anchor, dependencies, task, shared lane checks and rollback. Verify-only means inspect integration, not a finding or a request to rewrite the file. Anchors for those cards are navigation aids. No performance or trading qualification.

## Critical path

1. A01 first. Reproduced `cargo fmt --all -- --check` parse failure at `src/screen/dashboard.rs:11`. Resolve lines 11–15 keeping research_export and strategy_link. Check both call sites. In `projects/flowsurface-snapshot` run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, `cargo build --workspace --release --locked`. Stop at first failure. Also run `python -m pytest scripts/algotrading/tests`; account for skips separately.
2. A02 before downstream work. Freeze a tiny independent event fixture with IDs, units, exchange and availability times. Verify canonical state after each prefix. Separate book resnapshot from missing trade backfill; mark unresolved trade history incomplete. Then A03/A06/A10 in parallel.
3. A04/A05 after A03. A07 and A09 after A06; A08 only after A07. Paper only. For each proposed edit reproduce the failing case first, make the smallest change, rerun both cases and the workspace gates. Preserve passing implementations.
4. Compare the repaired baseline with one change at a time. Alternate five paired release trials on identical hardware, driver, renderer, viewport and trace. Use an independent arrival clock at 1x and 5x plus idle, reconnect and resize. Record p50/p95/p99 queue age, input-to-present, snapshot time, frame time, peak RSS and lost events. Reject any digest mismatch, unexplained loss, silent gap or journal discrepancy. Retain the simpler version when gains fall inside run variation.

Proposed acceptance, not results: 30 FPS under load; DOM/tape snapshot p95 below 2/1 ms respectively; input and event-to-display p95 below 100 ms each; RSS below 2.5 GB during an eight-hour soak. No DeepCharts speed comparison.

## Research provenance

Codex gpt-6.3-astra assigned the lanes. Luna (gpt-6-luna) and Terra (gpt-6.1-terra) examined selected excerpts, not the whole diff. Ten fresh agy egm-design calls supplied counterexamples to lane drafts (gemini-helium-high requested; response metadata did not attest model). Cases edited for consistency. Not independent sign-off on the final package. Earlier incomplete batches excluded. Prior comparative leads below are fixture ideas, not benchmark evidence.

## A01 — build CI

Analyst: Luna · Requires: none · Inspect `.github/workflows/checks.yml:4` (`pull_request`).

Excerpt review: CI excerpt shows format and Clippy jobs, but truncates before their commands and omits test or target coverage. dashboard.rs contains unresolved merge-conflict markers.

Build: resolve dashboard lines 11–15 retaining both modules; scan six or more character markers; require fmt, locked clippy/test/build before profiling. Check feature-only breakage separately from default CI and packaging.

- Control: Both dashboard modules resolve; all locked gates exit zero.
- Challenge: Insert an 8-char conflict marker "<<<<<<<< HEAD" (conflict-marker-size=8) in dashboard: expected scan to flag it and fail before profiling, not skip markers outside 6-7 characters.
- Rollback: Keep the parse repair; revert only the new matrix job.

<details><summary>File cards (26)</summary>

- [.github/workflows/checks.yml](A01-001.obj)
- [projects/flowsurface-snapshot/Cargo.lock](A01-002.obj)
- [projects/flowsurface-snapshot/assets/fonts/fontello.json](A01-003.obj)
- [projects/flowsurface-snapshot/assets/fonts/icons.ttf](A01-004.obj)
- [projects/flowsurface-snapshot/data/Cargo.toml](A01-005.obj)
- [projects/flowsurface-snapshot/data/build.rs](A01-006.obj)
- [projects/flowsurface-snapshot/data/src/chart.rs](A01-038.obj)
- [projects/flowsurface-snapshot/data/src/config.rs](A01-061.obj)
- [projects/flowsurface-snapshot/data/src/config/state.rs](A01-063.obj)
- [projects/flowsurface-snapshot/data/src/lib.rs](A01-066.obj)
- [projects/flowsurface-snapshot/data/src/metadata.rs](A01-069.obj)
- [projects/flowsurface-snapshot/exchange/Cargo.toml](A01-106.obj)
- [projects/flowsurface-snapshot/scripts/soak.sh](A01-148.obj)
- [projects/flowsurface-snapshot/src/autosave.rs](A01-149.obj)
- [projects/flowsurface-snapshot/src/layout.rs](A01-152.obj)
- [projects/flowsurface-snapshot/src/logger.rs](A01-153.obj)
- [projects/flowsurface-snapshot/src/main.rs](A01-154.obj)
- [projects/flowsurface-snapshot/src/modal/layout_manager.rs](A01-161.obj)
- [projects/flowsurface-snapshot/src/modal/network_editor.rs](A01-162.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard.rs](A01-167.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/bookmarks.rs](A01-169.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/demo.rs](A01-170.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/preset.rs](A01-195.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/workspace_presets.rs](A01-203.obj)
- [projects/flowsurface-snapshot/src/style.rs](A01-204.obj)
- [projects/flowsurface-snapshot/src/version.rs](A01-205.obj)

</details>

## A02 — stream recovery

Analyst: Terra · Requires: A01 · Inspect `projects/flowsurface-snapshot/data/src/aggr/time.rs:106` (`insert_klines_report`).

Excerpt review: Sequence-bearing trades at or below the last seen sequence are dropped; forward gaps are marked. The excerpts do not show gap recovery or unsequenced-trade deduplication.

Recovery: For contiguous sequences use a bounded window per venue/instrument/session. Buffer 5,7,6,6 into 5,6,7. Missing 6 at timeout or queue overflow invalidates continuity; resnapshot with generation guard. Never infer contiguous IDs on unsupported feeds. tradoor and OrderFlowMap: compare bucket boundaries across reconnect overlap.

- Control: Sequence 5,6,7 commits three unique trades.
- Challenge: Receive 5, 7, 6(px=10), 6(px=11). Naive ID-only dedup silently drops the conflict; expected: detect payload mismatch, invalidate continuity, and trigger resnapshot.
- Rollback: Pause consumption and rebuild from a trusted snapshot.

<details><summary>File cards (27)</summary>

- [projects/flowsurface-snapshot/data/src/aggr.rs](A02-029.obj)
- [projects/flowsurface-snapshot/data/src/aggr/bars.rs](A02-030.obj)
- [projects/flowsurface-snapshot/data/src/aggr/ticks.rs](A02-031.obj)
- [projects/flowsurface-snapshot/data/src/aggr/ticks/tests.rs](A02-032.obj)
- [projects/flowsurface-snapshot/data/src/aggr/time.rs](A02-033.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter.rs](A02-107.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/client.rs](A02-108.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub.rs](A02-109.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/binance.rs](A02-110.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/binance/fetch.rs](A02-111.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/binance/stream.rs](A02-113.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/bybit.rs](A02-114.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/bybit/stream.rs](A02-116.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/bybit/trades.rs](A02-117.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/hyperliquid/stream.rs](A02-118.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/mexc/stream.rs](A02-120.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/okex.rs](A02-121.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/okex/stream.rs](A02-123.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/okex/trades.rs](A02-124.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/tap.rs](A02-125.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/ws.rs](A02-126.obj)
- [projects/flowsurface-snapshot/exchange/src/lib.rs](A02-129.obj)
- [projects/flowsurface-snapshot/exchange/src/unit.rs](A02-131.obj)
- [projects/flowsurface-snapshot/src/connector/client.rs](A02-150.obj)
- [projects/flowsurface-snapshot/src/connector/fetcher.rs](A02-151.obj)
- [projects/flowsurface-snapshot/src/modal/pane/stream.rs](A02-163.obj)
- [projects/flowsurface-snapshot/src/modal/pane/stream/bars.rs](A02-164.obj)

</details>

## A03 — footprint

Analyst: Luna · Requires: A02 · Inspect `projects/flowsurface-snapshot/data/src/chart/kline/footprint.rs:952` (`stacked_imbalance_zones`).

Excerpt review: The excerpts show stacked-zone validation and aggregation, but not how footprint volumes or deltas are calculated; correctness cannot be confirmed.

Footprint: maintain exact signed bins separately from display. Compare ratios via scaled i128 products. Strict 115:100 at 15% fails; 116 passes. Compare incremental cache with a full rebuild after rejection and eviction. LiquidityMapperFast and flowdepth: test zoom invariance and sparse profile gaps.

- Control: Buy 7 sell 3 yields total 10 and delta 4 across zoom.
- Challenge: Signed bins -100:-116 at 15%: naive i128 cross-product gives -10000 > -13340 (false pass); expected fail via non-positive bin guard.
- Rollback: Switch to exact full recomputation.

<details><summary>File cards (72)</summary>

- [projects/flowsurface-snapshot/data/indicators/sources/anchored-vwap.ind](A03-009.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/average-true-range.ind](A03-010.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/bollinger-bands.ind](A03-011.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/delta-acceleration.ind](A03-012.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/delta-windows.ind](A03-013.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/delta-z-score.ind](A03-014.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/directional-movement.ind](A03-015.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/donchian-channels.ind](A03-016.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/ichimoku-cloud.ind](A03-017.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/keltner-channels.ind](A03-018.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/key-levels.ind](A03-019.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/macd.ind](A03-020.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/market-structure.ind](A03-021.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/moving-averages.ind](A03-022.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/order-blocks.ind](A03-023.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/rolling-vwap.ind](A03-024.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/session-cvd.ind](A03-025.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/stochastic.ind](A03-026.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/supertrend.ind](A03-027.obj)
- [projects/flowsurface-snapshot/data/indicators/sources/volume-delta.ind](A03-028.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline.rs](A03-042.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/chart_data.rs](A03-043.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/drawing.rs](A03-044.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/footprint.rs](A03-045.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/indicators/scripting.rs](A03-046.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/orderflow.rs](A03-047.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/orderflow/value_area.rs](A03-048.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/orderflow/zones.rs](A03-049.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/poc.rs](A03-050.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/series.rs](A03-051.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies.rs](A03-052.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/analysis.rs](A03-053.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/analysis/tests.rs](A03-054.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/big_trades.rs](A03-055.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/tpo.rs](A03-056.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/tpo_merge.rs](A03-057.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/tpo_shape.rs](A03-058.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/studies/volume_profile.rs](A03-059.obj)
- [projects/flowsurface-snapshot/data/src/chart/kline/viewport.rs](A03-060.obj)
- [projects/flowsurface-snapshot/data/tests/bundled_indicators.rs](A03-102.obj)
- [projects/flowsurface-snapshot/indicator-engine/LANGUAGE.md](A03-132.obj)
- [projects/flowsurface-snapshot/indicator-engine/src/frame.rs](A03-133.obj)
- [projects/flowsurface-snapshot/indicator-engine/src/intrinsic.rs](A03-134.obj)
- [projects/flowsurface-snapshot/indicator-engine/src/lib.rs](A03-135.obj)
- [projects/flowsurface-snapshot/indicator-engine/src/parser/compiler/expressions.rs](A03-136.obj)
- [projects/flowsurface-snapshot/indicator-engine/src/parser/compiler/metadata.rs](A03-137.obj)
- [projects/flowsurface-snapshot/indicator-engine/src/warmup.rs](A03-138.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline.rs](A03-175.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/drawing.rs](A03-176.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/history.rs](A03-177.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/layout.rs](A03-178.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/presentation.rs](A03-179.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/print_jump.rs](A03-180.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/profile.rs](A03-181.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/profile/tpo.rs](A03-182.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/settings.rs](A03-183.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/studies.rs](A03-184.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/kline/viewport.rs](A03-185.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline.rs](A03-213.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/axes.rs](A03-214.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/drawing.rs](A03-215.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/drawing/profiles.rs](A03-216.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/footprint.rs](A03-217.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/painting.rs](A03-218.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/painting/plot.rs](A03-219.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/studies.rs](A03-220.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/studies/big_trades.rs](A03-221.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/studies/developing.rs](A03-222.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/studies/nodes.rs](A03-223.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/studies/tpo.rs](A03-224.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/studies/volume_profile.rs](A03-225.obj)
- [projects/flowsurface-snapshot/src/widget/chart/kline/trade_marks.rs](A03-226.obj)

</details>

## A04 — heatmap

Analyst: Terra · Requires: A02, A03 · Inspect `projects/flowsurface-snapshot/src/widget/chart/heatmap/scene/depth_grid.rs:261` (`tex_w`).

Excerpt review: The excerpts alone cannot establish whether liquidity changes are accurately reflected; snapshot ingestion and rendering behavior are not shown.

Heatmap: share floor division and anchor phase across shader, tooltip and CPU. At step 4 offsets -1 and 0 must differ. Clear ring on jumps >= width; cap bytes before allocation, compare dirty uploads against full raster. openflow and terminal: compare incremental rendering with a full raster after recentering.

- Control: Offsets -4 through -1 map to bin -1 at width 4.
- Challenge: With width=8, jumping x=5 to x=-3 (delta -8) must clear the entire ring and match a full raster, not keep stale columns.
- Rollback: Disable incremental uploads and rebuild texture.

<details><summary>File cards (13)</summary>

- [projects/flowsurface-snapshot/data/src/chart/heatmap.rs](A04-039.obj)
- [projects/flowsurface-snapshot/data/src/chart/heatmap/flow.rs](A04-040.obj)
- [projects/flowsurface-snapshot/data/src/chart/heatmap/indicators.rs](A04-041.obj)
- [projects/flowsurface-snapshot/data/src/panel/liquidity.rs](A04-073.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/heatmap.rs](A04-173.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/settings/heatmap.rs](A04-190.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap.rs](A04-206.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap/instance.rs](A04-207.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap/scene/depth_grid.rs](A04-208.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap/scene/indicator.rs](A04-209.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap/scene/pipeline/circle.rs](A04-210.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap/ui/indicator.rs](A04-211.obj)
- [projects/flowsurface-snapshot/src/widget/chart/heatmap/ui/overlay.rs](A04-212.obj)

</details>

## A05 — DOM tape

Analyst: Luna · Requires: A02, A03 · Inspect `projects/flowsurface-snapshot/src/screen/dashboard/pane/content/timesales.rs:835` (`CursorMoved`).

Excerpt review: The excerpts show canvas drawing from panel state and ladder snapshot refreshes, but no DOM tape implementation or evidence that a DOM tape stays synchronized.

Tape: reduce every event, publish only dirty immutable snapshots at frame boundaries. Preserve expiry and immediate gap notices. Use monotone deque for FIFO maxima, counted tree for mutable groups; compare ties and eviction to full scans. TapeFlow and honeycomb-charts: isolate layer redraw from ingestion. Compare FIFO aggregation with DABA Lite (arXiv:2009.13768) only if tail spikes persist.

- Control: 50 packets before one flush give one publication and 50 applied updates.
- Challenge: For 1,3,2 expose pending continuity immediately at 3; resolve at 2. Never conflate temporary reorder with confirmed loss.
- Rollback: Resume eager publication; retain loss counters.

<details><summary>File cards (18)</summary>

- [projects/flowsurface-snapshot/data/src/layout/pane.rs](A05-065.obj)
- [projects/flowsurface-snapshot/data/src/panel.rs](A05-071.obj)
- [projects/flowsurface-snapshot/data/src/panel/ladder.rs](A05-072.obj)
- [projects/flowsurface-snapshot/data/src/panel/tape_flow.rs](A05-074.obj)
- [projects/flowsurface-snapshot/data/src/panel/timesales.rs](A05-075.obj)
- [projects/flowsurface-snapshot/data/src/perf.rs](A05-077.obj)
- [projects/flowsurface-snapshot/data/src/snapshot.rs](A05-100.obj)
- [projects/flowsurface-snapshot/src/perf.rs](A05-165.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content.rs](A05-172.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/ingest_cost.rs](A05-174.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/ladder.rs](A05-186.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/timesales.rs](A05-188.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/settings.rs](A05-189.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/settings/ladder.rs](A05-191.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/settings/timesales.rs](A05-192.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/state.rs](A05-193.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/tape_links.rs](A05-201.obj)
- [projects/flowsurface-snapshot/src/widget/study_configurator.rs](A05-227.obj)

</details>

## A06 — replay

Analyst: Terra · Requires: A02 · Inspect `projects/flowsurface-snapshot/data/src/replay.rs:4535` (`seek`).

Excerpt review: Seek rebuilds reducers from a checkpoint or fresh state, then applies timeline entries in order; repeated-run determinism is not established by this excerpt.

Replay: order by availability and stable ordinal; advance generation monotonically on seek. Compare complete reducer digest to sequential prefix at equal timestamps. Reject late obsolete results and retain native quantities. StrixCharts and tradecanvas: distinguish prefix rebuild from slicing already computed future state.

- Control: Seek twice to same cutoff matches prefix including ties.
- Challenge: Start at gen 0, dispatch op A (t=5). Seek to t=3 resets gen to 0; op A resolves late. Expected: reject op A; digest matches sequential prefix at t=3.
- Rollback: Disable checkpoints; replay from origin.

<details><summary>File cards (11)</summary>

- [projects/flowsurface-snapshot/data/src/config/recording.rs](A06-062.obj)
- [projects/flowsurface-snapshot/data/src/raw_frames.rs](A06-078.obj)
- [projects/flowsurface-snapshot/data/src/recorder.rs](A06-079.obj)
- [projects/flowsurface-snapshot/data/src/recorder/tests.rs](A06-080.obj)
- [projects/flowsurface-snapshot/data/src/replay.rs](A06-081.obj)
- [projects/flowsurface-snapshot/data/src/replay/bench_tests.rs](A06-082.obj)
- [projects/flowsurface-snapshot/data/src/replay/bookmarks.rs](A06-083.obj)
- [projects/flowsurface-snapshot/data/src/replay/bookmarks/tests.rs](A06-084.obj)
- [projects/flowsurface-snapshot/src/recording.rs](A06-166.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/recording.rs](A06-196.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/replay.rs](A06-197.obj)

</details>

## A07 — paper ledger

Analyst: Luna · Requires: A06 · Inspect `projects/flowsurface-snapshot/data/src/paper.rs:4393` (`fee_cents_from_notional`).

Excerpt review: Each fill updates position cost, adds gross realized P&L less fees to cash, then values open positions at the mark. Saturating equity additions can conceal overflow.

Ledger: checked fixed-point journal entries keyed by fill ID; atomic cash, cost basis, realized P&L and fee posting. Compare partial close and reversal to independent integer ledger; duplicate fill must not move cash. quant-backtest-framework and tredye-noti: compare fill timing and fee conventions, not profitability.

- Control: Flat round trip at unchanged price loses exactly fees.
- Challenge: Repost fill F1 (qty 2, price 105 vs original 100): must reject with conflict error; cash, cost basis, realized P&L, fees, and stored F1 entry stay unchanged.
- Rollback: Freeze paper writes and reconcile immutable journal.

<details><summary>File cards (10)</summary>

- [projects/flowsurface-snapshot/data/src/journal.rs](A07-064.obj)
- [projects/flowsurface-snapshot/data/src/paper.rs](A07-076.obj)
- [projects/flowsurface-snapshot/data/src/risk.rs](A07-098.obj)
- [projects/flowsurface-snapshot/data/src/trade_snapshot.rs](A07-101.obj)
- [projects/flowsurface-snapshot/data/tests/fixtures/paper-journal-v1.json](A07-103.obj)
- [projects/flowsurface-snapshot/data/tests/paper_funding_queue.rs](A07-104.obj)
- [projects/flowsurface-snapshot/data/tests/paper_risk.rs](A07-105.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/orders.rs](A07-171.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/paper_desk.rs](A07-194.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/trade_snapshots.rs](A07-202.obj)

</details>

## A08 — worker approvals

Analyst: Terra · Requires: A07 · Inspect `projects/flowsurface-snapshot/src/screen/dashboard/strategy_link.rs:471` (`restart_reader`).

Excerpt review: The excerpt routes approval messages to approve(), but does not show worker execution or enforcement.

Worker: bind approval to account, strategy revision, candle and intent digest; atomically consume once with paper submission. Crash after commit before ack must replay original result; reject stale epochs. Force worker restart between journal commit and acknowledgement.

- Control: Matching paper approval permits one submission.
- Challenge: Approval A commits for digest X, crashes before ack; retry sends approval A with digest Y. Expected: reject binding mismatch without replaying X or consuming again.
- Rollback: Disable submissions; preserve consumed IDs.

<details><summary>File cards (4)</summary>

- [projects/flowsurface-snapshot/data/src/live_signals.rs](A08-067.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/live_worker.py](A08-143.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/tests/test_live_worker.py](A08-146.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/strategy_link.rs](A08-200.obj)

</details>

## A09 — research leakage

Analyst: Luna · Requires: A06 · Inspect `projects/flowsurface-snapshot/src/screen/dashboard/assistant.rs:851` (`live`).

Excerpt review: The excerpt adds live research context to search results and runs similarity against the dataset’s final bar. It does not show whether research data is time-bounded or leakage-checked.

Research: freeze point-in-time input manifest; purge training labels crossing holdout; bind assistant context to run ID and cutoff. Mutating future bars must not alter earlier output. Hold out by availability time, not display timestamp.

- Control: Cutoff manifest reproduces same output from unchanged prefix.
- Challenge: Retroactively restate a pre-cutoff bar or fundamental with a post-cutoff ingestion timestamp; rebuilding for the same cutoff must exclude the revision and match the original manifest hash and predictions.
- Rollback: Quarantine affected runs and rebuild frozen inputs.

<details><summary>File cards (28)</summary>

- [projects/flowsurface-snapshot/data/examples/research_run.rs](A09-007.obj)
- [projects/flowsurface-snapshot/data/examples/similar_setups.rs](A09-008.obj)
- [projects/flowsurface-snapshot/data/src/assistant.rs](A09-035.obj)
- [projects/flowsurface-snapshot/data/src/assistant/claude.rs](A09-036.obj)
- [projects/flowsurface-snapshot/data/src/assistant/knowledge.rs](A09-037.obj)
- [projects/flowsurface-snapshot/data/src/research.rs](A09-085.obj)
- [projects/flowsurface-snapshot/data/src/research/dataset_io.rs](A09-086.obj)
- [projects/flowsurface-snapshot/data/src/research/export_runner.rs](A09-087.obj)
- [projects/flowsurface-snapshot/data/src/research/flow.rs](A09-088.obj)
- [projects/flowsurface-snapshot/data/src/research/grid.rs](A09-089.obj)
- [projects/flowsurface-snapshot/data/src/research/lab.rs](A09-090.obj)
- [projects/flowsurface-snapshot/data/src/research/manual.rs](A09-091.obj)
- [projects/flowsurface-snapshot/data/src/research/signals.rs](A09-092.obj)
- [projects/flowsurface-snapshot/data/src/research/signals_walk.rs](A09-093.obj)
- [projects/flowsurface-snapshot/data/src/research/similar.rs](A09-094.obj)
- [projects/flowsurface-snapshot/data/src/research/stats.rs](A09-095.obj)
- [projects/flowsurface-snapshot/data/src/research/trade_marks.rs](A09-096.obj)
- [projects/flowsurface-snapshot/data/src/research/workbench.rs](A09-097.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/README.md](A09-139.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/export_batch.py](A09-140.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/export_signals.py](A09-141.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/list_strategies.py](A09-142.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/tests/test_batch.py](A09-144.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/tests/test_export.py](A09-145.obj)
- [projects/flowsurface-snapshot/scripts/algotrading/tests/test_variants.py](A09-147.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/assistant.rs](A09-168.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/research.rs](A09-198.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/research_export.rs](A09-199.obj)

</details>

## A10 — derivatives

Analyst: Terra · Requires: A02 · Inspect `projects/flowsurface-snapshot/data/src/market_scan.rs:757` (`open_interest_change`).

Excerpt review: Snapshot change uses coin-denominated values; ingested change has an unspecified unit. Snapshot freshness depends on current(), whose implementation is absent.

Derivatives: normalize instrument multiplier and units before change calculation. Require positive comparable baseline, source timestamp and venue TTL. Reject stale, future or zero-base samples; show unavailable rather than zero. Keep liquidation side conventions venue-specific; stale option chains must not mix expiries or timestamps.

- Control: 100 to 105 yields fractional 0.05.
- Challenge: Base 100, TTL 5s, now=103s: OI 105 (t=102s) arrives before 95 (t=100s). Both pass TTL; expected: reject t=100s out-of-order sample, retain +5%.
- Rollback: Hide derived values until normalized samples return.

<details><summary>File cards (18)</summary>

- [projects/flowsurface-snapshot/data/src/alerts.rs](A10-034.obj)
- [projects/flowsurface-snapshot/data/src/market_scan.rs](A10-068.obj)
- [projects/flowsurface-snapshot/data/src/options.rs](A10-070.obj)
- [projects/flowsurface-snapshot/data/src/scanner.rs](A10-099.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/binance/liquidations.rs](A10-112.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/bybit/liquidations.rs](A10-115.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/liquidation_feed.rs](A10-119.obj)
- [projects/flowsurface-snapshot/exchange/src/adapter/hub/okex/liquidations.rs](A10-122.obj)
- [projects/flowsurface-snapshot/exchange/src/derivatives.rs](A10-127.obj)
- [projects/flowsurface-snapshot/exchange/src/funding.rs](A10-128.obj)
- [projects/flowsurface-snapshot/exchange/src/options.rs](A10-130.obj)
- [projects/flowsurface-snapshot/src/market_intel.rs](A10-155.obj)
- [projects/flowsurface-snapshot/src/market_intel/feed.rs](A10-156.obj)
- [projects/flowsurface-snapshot/src/market_intel/schedule.rs](A10-157.obj)
- [projects/flowsurface-snapshot/src/market_intel/store.rs](A10-158.obj)
- [projects/flowsurface-snapshot/src/market_intel/tests.rs](A10-159.obj)
- [projects/flowsurface-snapshot/src/market_intel/view.rs](A10-160.obj)
- [projects/flowsurface-snapshot/src/screen/dashboard/pane/content/scanner.rs](A10-187.obj)

</details>
