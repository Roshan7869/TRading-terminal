# Trading terminal research and FlowSurface snapshot

A consolidated research archive and Rust order-flow trading terminal workspace inspired by DeepChart/DeepDOM and other market-structure tools.

## Repository layout

- `projects/flowsurface-snapshot/`: active Rust workspace tracked at `main` (`09083fa`, with Wave 0–4 P0–P1 hardening in progress). Mixed crate licenses apply:
  - `GPL-3.0-or-later`: `flowsurface` (`projects/flowsurface-snapshot/Cargo.toml`) and `flowsurface-data` (`projects/flowsurface-snapshot/data/Cargo.toml`).
  - `MIT`: `flowsurface-exchange` (`projects/flowsurface-snapshot/exchange/Cargo.toml`).
  - `Apache-2.0`: `flowsurface-indicator-engine` (`projects/flowsurface-snapshot/indicator-engine/Cargo.toml`).
- `plann/`: ten-workstream correctness and optimization plan (`A01`–`A10`) originally generated against `23e1d56`. See the Re-Baseline Notice in [`plann/README.md`](plann/README.md) before acting on individual `.obj` cards.
- `research/LITERATURE-NOTES.md`: citation caveats and verification limits for the local paper index (including the two excluded placeholders and corrected attributions for arXiv `0904.0900` and `2403.09267`).
- `research/REFERENCES.md`: links recovered from the local research corpus.
- `research/paper-index-original.csv` and `research/paper-name-index-unverified.json`: historical research indexes, not independently verified bibliographies.
- `PROJECT-STATUS.md`: current milestone status (`09083fa` + Wave 0–4 hardening, `M6.3` scripted harness, `M6.4` evidence prep, `M7` double-lock).
- `projects/flowsurface-snapshot/PRIVACY.md`: network egress and local privacy policy, including optional Anthropic Claude API, Deribit public options, and Flowsurface-hosted endpoints.
- `projects/flowsurface-snapshot/scripts/algotrading/README.md`: Python Freqtrade strategy signal exporter and live paper-signal worker guide.
- `.github/workflows/checks.yml`: CI checks covering 6+ char conflict-marker scans, `cargo fmt`, `cargo clippy -- -D warnings`, `unbounded-channel` feature check, `cargo test`, release build, and Python `pytest`.

## Status and limitations

This is not a verified production terminal or a claim of parity with commercial products. `M6.3` runtime/laptop qualification and `M6.4` full evidence archiving remain pending; `M7` live routing is double-locked on `M6` acceptance and explicit owner approval. Review data provenance, crate licenses, and [`PROJECT-STATUS.md`](PROJECT-STATUS.md) before use. Binary builds, local sessions, credentials, datasets, scraped third-party text, model logs, and third-party cloned repositories are intentionally excluded.
