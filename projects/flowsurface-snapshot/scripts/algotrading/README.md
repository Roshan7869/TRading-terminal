# Strategy signal exporter

These scripts run your Freqtrade strategies on your local candle data and save their
entry and exit signals to files. The terminal can then load those files in its
Research drawer. The exporter also checks each strategy for look-ahead bias.

Your algotrading folder is `/home/roshan/Downloads/Algotrading`. The scripts live in
`scripts/algotrading` of the flowsurface repository. Replace the paths below with
your own if they differ.

## 1. Set up a Python environment

Your strategies need Freqtrade and TA-Lib, so install the same Freqtrade version they
were written for. The exported file records the version that was used.

```
python3 -m venv ~/venv-ft
~/venv-ft/bin/pip install freqtrade pytest
```

If TA-Lib fails to install, follow the Freqtrade install guide for your system first.

## 2. Export one strategy

```
cd ~/Downloads/flowsurface/scripts/algotrading
~/venv-ft/bin/python export_signals.py \
  --algotrading /home/roshan/Downloads/Algotrading \
  --strategy MacdRsiStrategy --pair BTC/USDT:USDT \
  --timerange 20200101- --out ~/signals/MacdRsiStrategy_BTC.jsonl
```

The first line of the file is a header with the settings and the check results. Every
line after it is one signal. Useful options: `--timeframe` (the default is the
strategy's own), `--strategy-file` (when two files define the same class name),
`--include-generated` and `--include-archived`.

## 3. Export all strategies

```
~/venv-ft/bin/python export_batch.py \
  --algotrading /home/roshan/Downloads/Algotrading \
  --out ~/signals --pairs BTC/USDT:USDT,SOL/USDT:USDT --timerange 20200101-
```

- `--jobs` is how many exports run at once (default 2).
- `--timeout` is the seconds allowed for one strategy and pair (default 900).
- `--strategies MacdRsiStrategy,EmaTrendFollowing` runs only the names you list.
- `--folders` picks the parts of `user_data/strategies` to use: `top`, `generated`,
  `ssrn`, `archived`. By default all four are considered, but archived strategies are
  skipped unless you add `--include-archived`.

Running it again only re-exports what changed: the strategy file, its helper files,
its parameter file or the candle files. Each run writes one `.jsonl` per strategy and
pair, plus `summary.txt` (a readable table) and `summary.json`. The command exits with
1 if any export failed. Failures are listed with their reason, and the other exports
still run.

A strategy written for a timeframe other than the data (for example 4h while the data
is 1h) runs on its own timeframe only if a candle file for that timeframe exists for
the pair. Otherwise it is listed as skipped. It is never run on different data
without saying so.

## 4. Load the signals in the terminal

In the terminal, open the Research drawer and choose "Exported strategy signals
folder". Pick the folder you used for `--out`, for example `~/signals`. The terminal
reads the `.jsonl` files that match the pair and timeframe you test, at most 500 per
run. Each file covers one pair, so export again for every pair you want to test.

After a run, "Show trades on chart" draws one strategy's simulated trades on any live
candlestick chart of the same market and timeframe.

### Order-flow data

The Research drawer can also check whether aggressive buying or selling agreed with
each entry. It finds `user_data/data/binance/cvd/BTCUSDT_cvd_1h.feather` by itself,
but that file covers only 30 days, which is too short for a test. For a longer check,
download the monthly kline files of the same market from Binance's public data site
(https://data.binance.vision, folder `data/futures/um/monthly/klines/BTCUSDT/1h`),
unzip them into one folder and enter that folder under "Order-flow data". They hold
the taker buy volume of every candle.

## 5. What the look-ahead check means

A strategy may only use candles that had already closed when it made a decision. The
exporter checks this by running the strategy on the data cut at many earlier points
and comparing those results with the full run.

- **clean**: the values at every checked point matched the full run.
- **biased**: at some earlier point a value depended on candles that were not yet
  known then. Common causes are `shift(-1)`, or a 4h value placed on the 1h candle that
  opens with the 4h candle. Do not trust the signals of a biased strategy.
- **unchecked**: the check could not run, for example because it was turned off or the
  strategy raised an error during the check.

The check samples points (25 by default, set with `--lookahead-points`). A clean
result is strong evidence, not a proof.

The check cannot see files that a strategy opens by itself, such as a CSV or a model
file. Changes to such files do not trigger a new export either, so delete the old
export when one changes.

If candles a strategy asked for were not available, the file's header lists them under
`missing_data`. Such a strategy may behave differently from your live bot.

The warm-up line is a separate, informational check. "drift" means the values depend
on how much history is loaded. A live bot loads a limited number of candles, so its
values can differ from the backtest. Strategies whose `startup_candle_count` is
smaller than their longest EMA usually show this.

## 6. What is not modelled

The exporter gives raw entry and exit signals from `populate_entry_trend` and
`populate_exit_trend`. It is not a backtest and does not report profit. These
features are not modelled:

- custom stoploss, custom exits and custom ROI
- custom stake amounts, position adjustment and protections
- leverage, funding fees and liquidation
- order timeouts, partial fills, slippage and fees

The header of each file lists under `not_modelled` which of these the strategy
defines.

## 7. Test other settings

A strategy's tunable values (the `IntParameter`, `DecimalParameter`,
`CategoricalParameter` and `BooleanParameter` lines in its code) can be run with
other values than the coded defaults. One such run is a **variant**.

Every variant counts as one more test. If you try twenty settings and keep the one
that looks best, that result has had twenty chances to look good by luck. Compare a
variant with the default, and treat a result that appears for one setting only as
doubtful. A variant that passes is not a proof that the settings work. In the terminal
each variant is its own export file, so it is one more test there too.

From the command line, one variant:

```
~/venv-ft/bin/python export_signals.py \
  --algotrading /home/roshan/Downloads/Algotrading \
  --strategy EmaTrendFollowing --pair BTC/USDT:USDT --timerange 20240101- \
  --set ema_fast=7 --set atr_multiplier=2.0 --out ~/signals/EmaTrendFollowing_fast7.jsonl
```

`--set NAME=JSON` can be repeated. The value is JSON: `7`, `2.0`, `true` or `"fast"`.
`--variant-file FILE` reads the same settings from a JSON object. The header records
the values in `variant`, and the full parameter list with ranges in `param_space`.

For a grid of settings, write a file:

```
{"strategy": "EmaTrendFollowing", "params": {"ema_fast": [7, 9], "atr_multiplier": [1.5, 2.0]}}
```

then run:

```
~/venv-ft/bin/python export_batch.py \
  --algotrading /home/roshan/Downloads/Algotrading \
  --out ~/signals --pairs BTC/USDT:USDT --timerange 20240101- --grid grid.json
```

The grid runs every combination, here four variants. The files are named
`EmaTrendFollowing__v-<code>__BTC_USDT_USDT__1h.jsonl`, next to the default export,
which is not touched. The summary goes to `summary-grid.txt` and `summary-grid.json`.
Each finished export prints a line `PROGRESS done/total`.

The limits:

- A grid holds at most 64 distinct combinations. Repeated values are counted once.
- A grid is for one strategy. `--grid` replaces `--strategies`.
- Only the strategy's own parameters can be changed, plus `stoploss` (from -1 up to 0)
  and `trailing_stop_positive` (above 0 and below 1). A parameter the strategy fixes
  (`load=False`) cannot be changed. Values outside the parameter's range are refused.
- Each variant gets its own look-ahead and warm-up checks. The fingerprint includes the
  variant, so a changed setting re-runs only that variant.
- If the strategy changes a value during its own start-up or indicator code, the
  variant is refused, because it would not be the one asked for.
- A timeout (`--timeout`) applies to each export, not to the whole grid.
- Stopping the batch with SIGTERM kills the exports that are running and exits with 143.

## 8. Safety

Exporting runs the strategy's own Python code on your computer. Export only strategies
you trust. The exporter refuses network access inside its own process, replaces the
signal bus with neutral values, and reads only strategy files, their parameter files
and candle data. It is not a sandbox against hostile code.

## Tests

```
~/venv-ft/bin/python -m pytest tests
```

The tests use temporary folders only.
