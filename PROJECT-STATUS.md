# Project status

## Where things are

- The app lives in `projects/flowsurface-snapshot/`. `main` is the current state.
- Crate licenses: `GPL-3.0-or-later` (`flowsurface`, `flowsurface-data`), `MIT` (`flowsurface-exchange`), `Apache-2.0` (`flowsurface-indicator-engine`).
- Old plans, research indexes and milestone logs were removed from the tree. They remain in git history at commit `1b51340` (folders `plann/`, `research/`, `docs/` and `projects/flowsurface-snapshot/execution/`).

## Milestone gates

- **M1–M5**: Recorded complete; final qualification still depends on `M6.4` evidence archiving.
- **M6.1 / M6.2**: Automated checks are wired in `.github/workflows/checks.yml` (6+ char conflict-marker scan, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `flowsurface-exchange --features unbounded-channel` check, `cargo test --workspace --locked`, `cargo build --workspace --release --locked`, and `pytest scripts/algotrading/tests`).
- **M6.3 (scripted harness ready; target laptop run pending)**: `projects/flowsurface-snapshot/scripts/soak.sh` provides a deterministic non-interactive scripted harness with separated evidence directories for `DEMO`, `Replay` (SHA-256-verified JSONL fixture), and `LivePublicFeed` across the 1-pane/multi-pane × scanner off/on matrix. Target-laptop 30-minute latency, loss, queue high-water mark, and memory-stability measurements remain outstanding.
- **M6.4 (evidence prep & rollback rehearsal)**: Pinned-revision logs, raw measurements, `1366x768` and `1920x1080` screenshots, failing-fixture reruns, and independent reviewer verdict must be archived together before claiming qualification. Rollback rehearsal checklist (reverse dependency order):
  1. Disable the new preset.
  2. Restore the saved layout copy.
  3. Retain versioned raw recordings and journals/ledgers read-only.
- **M7 (double-locked — planning only)**: Live-routing work is blocked on **both** completed `M6` qualification **and** explicit owner approval. No broker module, live credential path, or real-money order submission exists.

Key research directions: linked workspace; footprint, profile, VWAP and liquidity; scanner and alerts; event replay; research reproducibility; paper simulation and journaling. Treat inferred, unknown, and simulated data distinctly from live native feed data.
