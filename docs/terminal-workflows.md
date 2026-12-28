# Terminal workflows: evaluation and proposed design

This compares FlowSurface with the Terminal Blueprint (engineering blueprint 1.0, specs 00 to 07 and its visual guide) and proposes the same workflow design for this terminal. Checked against `main` at `09083fa` on 2026-12-28. Nothing in the app has been changed.

Paths are relative to `projects/flowsurface-snapshot/`.

- **Present**: works as the blueprint describes.
- **Partial**: some of it works; the gap is named.
- **Missing**: not found in the code.

## Summary

The calculations and the footprint charts are in good shape. The weak parts are the steps around them: setting up a replay, trading inside it, and setting risk rules. Four faults should be fixed before any new screen is built, because they make practice results or order entry unreliable.

## Gaps, ranked

### Priority 1: faults that affect results

| # | Fault | Evidence | Fix |
|---|---|---|---|
| 1 | **Replay speed can change a trade's result.** The paper engine is updated once per screen frame, from the last state of that frame, so every price inside the frame is merged. | Same recording, same bracket order: +$1.00 at 0.25x to 8x, −$1.00 at 16x (100 ms frames, target and stop both hit within 0.6 s). `src/screen/dashboard/replay.rs:1031`, `data/src/paper.rs:4865` | Feed each recorded event to the paper engine in order. Speed should change only the waiting time. |
| 2 | **After seeking back, no order can be placed** until replay passes the furthest point already reached. Clicking a journal fill during replay also seeks back. | The engine returns `ClockRegression`. `src/screen/dashboard/orders.rs:905`, `data/src/paper.rs:3057` | Seeking back starts a new branch with its own account state. The old report stays unchanged. |
| 3 | **The order ticket stays on the first instrument traded.** After one submit, choosing another chart does not move the ticket, and there is no control to change it. A new practice account resets it; the live-data paper account has no such button. | Found by reading the code, not by running the app. `src/screen/dashboard/orders.rs:2666`, `:3090` | Show an instrument picker on the ticket. Never change it silently when a chart changes. |
| 4 | **Position size ignores fees and slippage**, so a stopped trade can lose more than the chosen risk. | For the blueprint's first example the terminal gives 8, the blueprint 7. `data/src/risk.rs:279` | Add round-trip fees and expected slippage to the loss per unit, and show both before submit. |

### Priority 2: missing workflow steps

| # | Gap | Today | Blueprint |
|---|---|---|---|
| 5 | Replay setup | Load a recording or paste a file path; seek by milliseconds; clock shown in milliseconds; top speed 16x | Pick symbol, date and time, depth on or off, costs, then check coverage and start paused |
| 6 | Account and costs | Fixed at $1,000,000 and 5 bps; no latency or slippage control on screen, though the engine supports both (`orders.rs:826`) | Named SIM account with balance, fees, slippage and latency |
| 7 | Order ticket | Inside the bottom drawer; market, limit and stop only | Right-hand panel with buy and sell apart, bid/ask shortcuts, stop-limit, breakeven, trailing stop, Cancel and Flat |
| 8 | Orders on the chart | Fills are marked; working orders, stops and targets are not drawn | Draggable order lines over the footprint |
| 9 | Starter presets | Five workspaces, none matching the blueprint's three | Inspection, Context and Composite (below) |
| 10 | Risk rules | Daily loss, drawdown from peak, exposure, positions, risk per trade, kill switch | Also weekly loss, daily and weekly profit lock, trailing loss that starts after a set profit, timed pause, allowed hours, edit lock |
| 11 | Always-visible status | Source badge, plus notices when depth is resyncing or paused | Mode, account, currency, exchange time and feed age at all times |

### Priority 3: depth and reporting

| # | Gap | Today |
|---|---|---|
| 12 | Sessions | One UTC day only (`exchange/src/lib.rs`, `SessionTag`). No custom session hours. For crypto, Asia, London and New York windows would be the useful equivalent of regular and extended hours. |
| 13 | Profile input | Volume only, from candles or trades. No print-count mode, no minimum or maximum trade size filter. |
| 14 | Study settings | Changes apply at once. No preview, no Cancel back to the previous state, no saved revisions. Presets are overwritten on save (`data/src/layout/presets.rs:11`). |
| 15 | Report | Win rate, profit factor, expectancy, losing streak, realized drawdown, groups by setup, instrument and hour, CSV. Missing: long and short split, drawdown including open positions, run-up and adverse move in the CSV. |
| 16 | Run record | Each replay gets its own practice journal file, but not the recording, cost and settings versions that produced it. |
| 17 | Replay depth | In replay, market orders fill any size at the best price, and limit orders do not wait in a queue. Live-data paper trading models both (`data/src/paper.rs:4994`, `:4778`). |

## Workflow by workflow

### A. Launch: partial

| Step | Status | Notes |
|---|---|---|
| Choose replay or SIM | Partial | Replay and demo use a separate practice account, but the choice is implied by what is open. |
| Choose account | Missing | One live-data paper account and one practice account; no picker. |
| Choose venue and instrument | Present | Binance, Bybit, OKX, Hyperliquid, MEXC. |
| Snapshot, then live updates | Present | A gap pauses the pane and requests a new snapshot (`src/screen/dashboard/pane/state.rs:2267`). |
| Permanent status line | Partial | See gap 11. |
| Sign-in, root and expiry | Not needed | Local desktop app; the app lists no dated futures. |

### B. Build a workspace: partial

| Step | Status | Notes |
|---|---|---|
| Crosshair, ruler, levels, range anchor | Present | 13 drawing tools (`data/src/chart/kline/drawing.rs:98`). |
| Linked panes and saved layouts | Present | Link groups, layouts, chart presets. |
| Time, tick, volume, delta and range bars | Present | `data/src/chart.rs:57`, `data/src/aggr/bars.rs:87` |
| Orders, positions, journal tabs | Present | Bottom drawers. |
| Right-hand ticket | Missing | Gap 7. |
| Separate chart and execution instrument | Missing | Gap 3. |
| Preview, Apply, Cancel, revisions | Missing | Gap 14. |

### C. Starter presets: partial

| Preset | Already available | To add |
|---|---|---|
| **Inspection** | Bid × ask footprint, volume, delta, CVD. The Footprint workspace uses 5 minutes. | 1 minute, a volume / delta / delta % strip aligned under the bars, today's running high and low (Key Levels shows the previous day only) |
| **Context** | Session profile, anchored VWAP, big trades study. The Context workspace uses 4h, 1h, 15m and 30m. | One 5 minute chart with session split, ±2σ and ±3σ bands (one band multiplier today), big trades on |
| **Composite** | Range profile drawing, POC, value area, volume nodes | Volume on the left and signed delta on the right of one user range, with totals |

### D. Replay drill: partial

| Step | Status | Notes |
|---|---|---|
| Pick symbol, time, depth, costs | Missing | Gaps 5 and 6. |
| Check coverage | Partial | Gaps and damage are found and stop playback; shown after loading, not before. |
| Load earlier session context | Missing | A recording starts from its first event. |
| Play, pause, step one event or one bar | Present | `data/src/replay.rs` |
| Place a bracket | Present | Stop and target follow the filled quantity (`data/src/paper.rs:5465`). |
| Same result at any speed | **Faulty** | Gap 1. |
| Seek back into a new branch | **Faulty** | Gap 2. |
| Report, reopen a trade on its chart, export | Present | Fill links back to replay time; two CSV exports. |

### E. Risk setup: partial

| Step | Status | Notes |
|---|---|---|
| Add a SIM balance | Missing | Gap 6. |
| Set limits | Partial | Ten limits (`src/screen/dashboard/paper_desk.rs:68`); see gap 10. |
| Lock survives a price recovery | Present | A daily-loss lock holds until 00:00 UTC and cannot be cleared early. |
| Exits stay allowed during a lock | Present | Reductions pass; a reversal counts as new exposure. |
| Limits checked again at fill | Present | `data/src/paper.rs:6312` |
| Reject message | Partial | Rule, measured value and limit are shown for most rules; the next allowed time is not. |
| Freeze edits, preview breach, versions | Missing | Limits can be loosened at any time, though existing locks stay. |

## Calculation check

The blueprint's numbers were fed to the terminal's own functions in a temporary test that is not part of this change. The blueprint's Python files were read, not run.

| Example | Blueprint | Terminal | Result |
|---|---|---|---|
| Footprint: volume 337, delta +7 | 2.08% | 2.08% | Match |
| Footprint: 44 buys, 18 sells | 62, +26, 41.94% | 62, +26, 41.94% | Match |
| Sample tape | volume 12, delta +4, unknown 4, POC 101 | same | Match |
| Value area for 2, 6, 4 | 101 to 102, 10 of 12 | 101 to 102, 10 of 12 | Match |
| Equal rows 6, 2, 6 | POC is the lower price | POC is the higher price | Different rule, not an error |
| Short 2 at 100, cover at 103, no fees | −6 points | −6 points | Match |
| Same short with 105 in between | deepest loss 10 points | live risk 10, journal 6 | Journal counts realized results only (gap 15) |
| Size for stops 12, 18, 48 | 7, 5, 2 | 8, 5, 2 | Costs left out (gap 4) |

VWAP was not run on the blueprint's sample. The terminal's own VWAP tests pass and use the same formula. All `flowsurface-data` tests pass (814 passed, 3 ignored). No live exchange was used.

## Proposed workflow

One path, left to right. Each step shows what is ready and what blocks the next step.

1. **Start.** Choose *Live data with paper account*, *Replay* or *Demo*. Pick the account and see its balance, fees and rules. A thin status bar then stays visible: mode, account, instrument, exchange time, feed age.
2. **Open a preset.** Inspection, Context or Composite. The existing Liquidity, Replay and Paper workspaces stay.
3. **Set up a replay.** Choose a recording from a list with dates and coverage, a start time, speed, depth and costs. It loads paused.
4. **Trade.** The ticket sits on the right with its own instrument picker, separate buy and sell sides, and size from risk with costs included. Orders, stops and targets appear as lines on the chart.
5. **Stay inside the rules.** Limits are set per account. A rejected order names the rule, the value, the limit and when trading can resume.
6. **Review.** Open the report, choose a trade, return to its chart at that moment, add a note, export. Going back in time starts a new branch and leaves the report alone.

## Build order

| Stage | Contents | Done when |
|---|---|---|
| 1. Trustworthy replay | Gaps 1 to 4 and 17 | The same orders give identical fills, positions and locks at 1x and 16x, and after a seek and restore |
| 2. Replay and account setup | Gaps 5, 6, 11, 16 | A drill can be started from a date and a named account without typing milliseconds |
| 3. Ticket and chart orders | Gaps 7, 8 | A bracket can be placed, moved and cancelled from the chart |
| 4. Presets | Gaps 9, 12, 13 | The three presets open filled from the demo feed |
| 5. Risk and reports | Gaps 10, 14, 15 | Every blueprint policy and report example passes as a test |

## Left out on purpose

- **Browser app, server, PostgreSQL**: the blueprint proposes them. This is a single-user desktop app, so its boundaries are used but not its technology.
- **ES and MES, contract expiry, exchange holidays**: they apply to futures markets this app does not carry.
- **Order-count profiles**: they need order-level data that this app does not receive.
- **Real-money orders**: outside this plan. The paper engine has no live route.
