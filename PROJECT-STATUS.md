# Project status

## Current baseline (`09083fa` + Wave 0–4 hardening)

- **Repository HEAD**: `09083fa` (`Fix heatmap rows, footprint ratio ties and late trades (#17)`), following `aab2673` (`Repair main after the PR 9 merge (#16)`) and `b9f25ea` (`Plan FlowSurface correctness and optimization across ten workstreams`).
- **Wave 0–4 hardening (P0–P1)**: Local hardening changes on top of `09083fa` address CI gating (`.github/workflows/checks.yml`), stream/gap recovery, footprint/orderflow correctness, heatmap ring/grid handling, DOM/tape publication, paper ledger invariants, worker approvals, research walk-forward checks, derivatives freshness, and the deterministic soak harness (`projects/flowsurface-snapshot/scripts/soak.sh`). These changes do not by themselves constitute completed runtime qualification.
- **Crate licenses**: Mixed licensing across the workspace — `GPL-3.0-or-later` (`flowsurface`, `flowsurface-data`), `MIT` (`flowsurface-exchange`), and `Apache-2.0` (`flowsurface-indicator-engine`).
- **Planning and research docs**:
  - `plann/`: originally generated against `23e1d56`; re-baselined via the top-of-file notice in [`plann/README.md`](plann/README.md) to reflect PRs `#16`, `#17`, and Waves 0–4 superseding `A01`–`A04` and `A10` items.
  - `research/LITERATURE-NOTES.md`: records citation limits for the 48-entry index (two excluded placeholders; corrected attributions for arXiv `0904.0900` and `2403.09267`; primary-source verification still required).

## Milestone gates

- **M1–M5**: Recorded complete in the historical controller (`projects/flowsurface-snapshot/execution/milestones.json`); final qualification still depends on `M6.4` evidence archiving.
- **M6.1 / M6.2**: Automated checks are wired in `.github/workflows/checks.yml` (6+ char conflict-marker scan, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `flowsurface-exchange --features unbounded-channel` check, `cargo test --workspace --locked`, `cargo build --workspace --release --locked`, and `pytest scripts/algotrading/tests`).
- **M6.3 (scripted harness ready; target laptop run pending)**: `projects/flowsurface-snapshot/scripts/soak.sh` provides a deterministic non-interactive scripted harness with separated evidence directories for `DEMO`, `Replay` (SHA-256-verified JSONL fixture), and `LivePublicFeed` across the 1-pane/multi-pane × scanner off/on matrix. Target-laptop 30-minute latency, loss, queue high-water mark, and memory-stability measurements remain outstanding.
- **M6.4 (evidence prep & rollback rehearsal)**: Pinned-revision logs, raw measurements, `1366x768` and `1920x1080` screenshots, failing-fixture reruns, and independent reviewer verdict must be archived together before claiming qualification. Rollback rehearsal checklist (reverse dependency order):
  1. Disable the new preset.
  2. Restore the saved layout copy.
  3. Retain versioned raw recordings and journals/ledgers read-only.
- **M7 (double-locked — planning only)**: Live-routing work is blocked on **both** completed `M6` qualification **and** explicit owner approval. No broker module, live credential path, or real-money order submission exists.

Key research directions: linked workspace; footprint, profile, VWAP and liquidity; scanner and alerts; event replay; research reproducibility; paper simulation and journaling. Treat inferred, unknown, and simulated data distinctly from live native feed data.
