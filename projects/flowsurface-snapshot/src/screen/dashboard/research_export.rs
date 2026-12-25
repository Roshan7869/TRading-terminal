//! "Python strategy parameters" section of the Research drawer. It picks a
//! Python strategy from the signals folder and exports variants of its
//! settings, which the research run then tests.
//!
//! The export runs on a blocking thread through `Task::sip`, the same way as a
//! research run. Each export carries a generation number, and a result from an
//! older export is dropped. Closing the drawer, or starting another export,
//! stops the one in flight.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use data::research::dataset_io::CandleFile;
use data::research::export_runner::{
    self, ExportJob, ExportOutcome, ExportableStrategy, GRID_LIMIT,
};
use data::research::signals::ParamSpace;
use iced::task::{Handle, Straw, sipper};
use iced::widget::{button, column, container, pick_list, row, text, text_input};
use iced::{Element, Length, Task, Theme};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::style::text_size;

/// Where the exporter scripts are, when this build runs from its checkout.
const DEFAULT_SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/algotrading");
const PYTHON_PLACEHOLDER: &str = "~/venv-ft/bin/python";
const TRUST_TEXT: &str = "This runs your own strategy code on this computer. Export only strategies you trust. Every setting is one more test, so passing gets harder.";
const SHOWN_MESSAGES: usize = 10;

#[derive(Debug, Clone)]
pub enum Message {
    Toggled,
    PythonChanged(String),
    AlgotradingChanged(String),
    ScriptsChanged(String),
    LoadPressed,
    Loaded {
        generation: u64,
        result: Result<Vec<ExportableStrategy>, String>,
    },
    StrategyPicked(StrategyChoice),
    ValueChanged {
        index: usize,
        text: String,
    },
    ExportPressed,
    StopPressed,
    Progress {
        generation: u64,
        line: String,
    },
    Finished {
        generation: u64,
        result: Result<ExportOutcome, String>,
    },
}

/// The app state the section needs from the rest of the drawer.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// The exported signals folder. The variant files are written there.
    pub signals_dir: Option<PathBuf>,
    /// The chosen candle file. Strategies are matched to its market.
    pub dataset: Option<CandleFile>,
}

/// A strategy in the pick list, by its place in the loaded list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategyChoice {
    index: usize,
    label: String,
}

impl std::fmt::Display for StrategyChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

/// The three paths, remembered with the other research settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedPaths {
    pub python: String,
    pub algotrading: String,
    pub scripts: String,
}

pub struct ExportPanel {
    open: bool,
    python: String,
    algotrading: String,
    scripts: String,
    loading: bool,
    load_generation: u64,
    load_error: Option<String>,
    strategies: Vec<ExportableStrategy>,
    /// The signals folder and dataset the list was loaded for.
    loaded_for: Option<(PathBuf, String)>,
    chosen: Option<usize>,
    values: Vec<String>,
    running: bool,
    run_generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    run_handle: Option<Handle>,
    progress: Option<String>,
    status: Option<String>,
    messages: Vec<String>,
}

impl Default for ExportPanel {
    fn default() -> Self {
        let scripts = if Path::new(DEFAULT_SCRIPTS).is_dir() {
            DEFAULT_SCRIPTS.to_owned()
        } else {
            String::new()
        };
        Self {
            open: false,
            python: String::new(),
            algotrading: String::new(),
            scripts,
            loading: false,
            load_generation: 0,
            load_error: None,
            strategies: Vec::new(),
            loaded_for: None,
            chosen: None,
            values: Vec::new(),
            running: false,
            run_generation: 0,
            cancel: None,
            run_handle: None,
            progress: None,
            status: None,
            messages: Vec::new(),
        }
    }
}

impl Drop for ExportPanel {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The text of the field, with a leading `~/` replaced by the home folder.
fn expand_home(text: &str) -> PathBuf {
    match text.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(rest),
            None => PathBuf::from(text),
        },
        None => PathBuf::from(text),
    }
}

fn dataset_key(candles: &CandleFile) -> String {
    format!("{}|{}|{}", candles.symbol, candles.pair, candles.timeframe)
}

/// Plain text for a value: numbers and words without quotes.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "unknown".to_owned(),
        other => other.to_string(),
    }
}

/// What a setting accepts, in plain words.
fn range_text(space: &ParamSpace) -> String {
    match space.kind.as_str() {
        "int" => format!(
            "whole number, {} to {}",
            bound(space.low),
            bound(space.high)
        ),
        "decimal" | "real" => format!("number, {} to {}", bound(space.low), bound(space.high)),
        "bool" => "true or false".to_owned(),
        "categorical" => {
            let options = space.options.as_deref().unwrap_or_default();
            format!(
                "one of: {}",
                options
                    .iter()
                    .map(value_text)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        _ => "cannot be changed here".to_owned(),
    }
}

fn bound(value: Option<f64>) -> String {
    value.map_or_else(|| "no limit".to_owned(), |v| v.to_string())
}

impl ExportPanel {
    pub fn saved_paths(&self) -> SavedPaths {
        SavedPaths {
            python: self.python.trim().to_owned(),
            algotrading: self.algotrading.trim().to_owned(),
            scripts: self.scripts.trim().to_owned(),
        }
    }

    /// Saved paths replace the defaults. Called once per session.
    pub fn restore_paths(&mut self, saved: SavedPaths) {
        if !saved.python.is_empty() {
            self.python = saved.python;
        }
        if !saved.algotrading.is_empty() {
            self.algotrading = saved.algotrading;
        }
        if !saved.scripts.is_empty() {
            self.scripts = saved.scripts;
        }
    }

    /// Stops the export in flight, if any. Its result is then ignored.
    pub fn stop(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.run_handle = None;
        if self.running {
            self.run_generation = self.run_generation.wrapping_add(1);
            self.running = false;
            self.progress = None;
            self.status = Some("Stopped. Exports that had already finished were kept.".to_owned());
        }
    }

    pub fn update(&mut self, message: Message, context: &Context) -> Task<Message> {
        match message {
            Message::Toggled => {
                self.open = !self.open;
                Task::none()
            }
            Message::PythonChanged(value) => {
                self.python = value;
                Task::none()
            }
            Message::AlgotradingChanged(value) => {
                self.algotrading = value;
                Task::none()
            }
            Message::ScriptsChanged(value) => {
                self.scripts = value;
                Task::none()
            }
            Message::LoadPressed => self.load(context),
            Message::Loaded { generation, result } => {
                self.apply_load(generation, result);
                Task::none()
            }
            Message::StrategyPicked(choice) => {
                self.pick(choice.index);
                Task::none()
            }
            Message::ValueChanged { index, text } => {
                if let Some(value) = self.values.get_mut(index) {
                    *value = text;
                }
                Task::none()
            }
            Message::ExportPressed => self.start_export(context),
            Message::StopPressed => {
                self.stop();
                Task::none()
            }
            Message::Progress { generation, line } => {
                if generation == self.run_generation && self.running {
                    self.progress = Some(line);
                }
                Task::none()
            }
            Message::Finished { generation, result } => {
                self.apply_finish(generation, result);
                Task::none()
            }
        }
    }

    fn load(&mut self, context: &Context) -> Task<Message> {
        let Some(dir) = context.signals_dir.clone() else {
            self.load_error = Some(
                "Choose the exported signals folder above first. The strategies are read from it."
                    .to_owned(),
            );
            return Task::none();
        };
        let Some(candles) = context.dataset.clone() else {
            self.load_error = Some(
                "Find data and choose a dataset first, so the strategies can be matched to its market."
                    .to_owned(),
            );
            return Task::none();
        };
        self.load_generation = self.load_generation.wrapping_add(1);
        let generation = self.load_generation;
        self.loading = true;
        self.load_error = None;
        self.strategies.clear();
        self.loaded_for = Some((dir.clone(), dataset_key(&candles)));
        self.chosen = None;
        self.values.clear();
        Task::perform(load_strategies(dir, candles), move |result| {
            Message::Loaded { generation, result }
        })
    }

    fn apply_load(&mut self, generation: u64, result: Result<Vec<ExportableStrategy>, String>) {
        if generation != self.load_generation {
            return;
        }
        self.loading = false;
        match result {
            Ok(strategies) if strategies.is_empty() => {
                self.load_error = Some(
                    "No Python strategy with settings was exported for this dataset's market. Export one with export_signals.py into the signals folder, then press Load strategies again."
                        .to_owned(),
                );
            }
            Ok(strategies) => {
                self.strategies = strategies;
                self.load_error = None;
            }
            Err(message) => self.load_error = Some(message),
        }
    }

    fn pick(&mut self, index: usize) {
        let Some(strategy) = self.strategies.get(index) else {
            return;
        };
        self.values = vec![String::new(); strategy.params.len()];
        self.chosen = Some(index);
        self.status = None;
    }

    fn chosen_strategy(&self) -> Option<&ExportableStrategy> {
        self.chosen.and_then(|index| self.strategies.get(index))
    }

    /// Why the export cannot start yet, in plain words, one line per cause.
    fn missing(&self, context: &Context) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.python.trim().is_empty() {
            missing.push("Type the Python program, for example ~/venv-ft/bin/python.");
        }
        if self.algotrading.trim().is_empty() {
            missing.push("Type the algotrading folder, the one that holds user_data.");
        }
        if self.scripts.trim().is_empty() {
            missing.push("Type the folder that holds export_batch.py.");
        }
        if context.signals_dir.is_none() {
            missing.push(
                "Choose the exported signals folder above. The variant files are written there.",
            );
        }
        if context.dataset.is_none() {
            missing.push("Find data and choose a dataset above, so the variants match its market.");
        }
        missing
    }

    /// Parsed values per setting, with the reason for each setting that does
    /// not parse. Empty lists keep the value in force.
    fn parsed_rows(&self) -> Vec<Result<Vec<Value>, String>> {
        let Some(strategy) = self.chosen_strategy() else {
            return Vec::new();
        };
        strategy
            .params
            .iter()
            .enumerate()
            .map(|(index, (name, space, _))| {
                let text = self
                    .values
                    .get(index)
                    .map(String::as_str)
                    .unwrap_or_default();
                export_runner::parse_values(space, text).map_err(|e| format!("{name}: {e}"))
            })
            .collect()
    }

    /// Number of variants the typed values make, or the reason they make none.
    fn count_line(&self) -> (Option<usize>, String) {
        let rows = self.parsed_rows();
        if let Some(error) = rows.iter().find_map(|row| row.as_ref().err()) {
            return (None, error.clone());
        }
        let count = rows
            .iter()
            .filter_map(|row| row.as_ref().ok())
            .filter(|values| !values.is_empty())
            .fold(0usize, |acc, values| {
                if acc == 0 {
                    values.len()
                } else {
                    acc.saturating_mul(values.len())
                }
            });
        if count == 0 {
            return (None, "Type values in at least one setting.".to_owned());
        }
        if count > GRID_LIMIT {
            return (
                None,
                format!(
                    "These values make {count} variants. The limit is {GRID_LIMIT}, so use fewer values."
                ),
            );
        }
        (
            Some(count),
            format!(
                "{count} {} will be exported",
                if count == 1 { "setting" } else { "settings" }
            ),
        )
    }

    fn start_export(&mut self, context: &Context) -> Task<Message> {
        if self.running {
            return Task::none();
        }
        let Some(strategy) = self.chosen_strategy().cloned() else {
            self.status = Some("Pick a strategy first.".to_owned());
            return Task::none();
        };
        let missing = self.missing(context);
        if let Some(first) = missing.first() {
            self.status = Some((*first).to_owned());
            return Task::none();
        }
        let Some(signals_dir) = context.signals_dir.clone() else {
            return Task::none();
        };
        let Some(candles) = context.dataset.as_ref() else {
            return Task::none();
        };
        let same_choice = self
            .loaded_for
            .as_ref()
            .is_some_and(|(dir, key)| *dir == signals_dir && *key == dataset_key(candles));
        if !same_choice {
            self.status = Some(
                "The dataset or the signals folder changed. Press Load strategies again."
                    .to_owned(),
            );
            return Task::none();
        }
        let (count, count_text) = self.count_line();
        if count.is_none() {
            self.status = Some(count_text);
            return Task::none();
        }

        let mut params: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for ((name, _, _), parsed) in strategy.params.iter().zip(self.parsed_rows()) {
            match parsed {
                Ok(values) if !values.is_empty() => {
                    params.insert(name.clone(), values);
                }
                Ok(_) => {}
                Err(message) => {
                    self.status = Some(message);
                    return Task::none();
                }
            }
        }

        let job = ExportJob {
            python: expand_home(self.python.trim()),
            scripts_dir: expand_home(self.scripts.trim()),
            algotrading: expand_home(self.algotrading.trim()),
            out_dir: signals_dir,
            strategy: strategy.name.clone(),
            strategy_file: strategy.file.clone(),
            pair: strategy.pair.clone(),
            timeframe: strategy.timeframe.clone(),
            timerange: strategy.timerange(),
            params,
        };

        // A new export supersedes one still in flight.
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.run_generation = self.run_generation.wrapping_add(1);
        let generation = self.run_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        let (task, handle) = Task::sip(
            export_sipper(job, cancel),
            move |line| Message::Progress { generation, line },
            move |result| Message::Finished { generation, result },
        )
        .abortable();
        self.run_handle = Some(handle.abort_on_drop());
        self.running = true;
        self.progress = Some("Starting the exports".to_owned());
        self.status = None;
        self.messages.clear();
        task
    }

    fn apply_finish(&mut self, generation: u64, result: Result<ExportOutcome, String>) {
        if generation != self.run_generation || !self.running {
            return;
        }
        self.running = false;
        self.progress = None;
        self.cancel = None;
        self.run_handle = None;
        match result {
            Ok(outcome) => {
                let skipped = if outcome.skipped > 0 {
                    format!(", {} skipped", outcome.skipped)
                } else {
                    String::new()
                };
                self.status = Some(format!(
                    "{} exported, {} failed{skipped}. Press Run research to test them.",
                    outcome.ok, outcome.failed
                ));
                self.messages = outcome.messages;
            }
            Err(message) => {
                self.status = Some(message);
                self.messages.clear();
            }
        }
    }

    pub fn view<'a>(&'a self, context: &Context) -> Element<'a, Message> {
        let toggle = button(
            text(if self.open {
                "Python strategy parameters: hide"
            } else {
                "Python strategy parameters: show"
            })
            .size(text_size::SMALL),
        )
        .on_press(Message::Toggled);
        let mut section = column![toggle].spacing(6).width(Length::Fill);
        if !self.open {
            return section.into();
        }

        section = section.push(small(TRUST_TEXT));
        section = section.push(label("Python program"));
        section = section.push(field(
            PYTHON_PLACEHOLDER,
            &self.python,
            Message::PythonChanged,
        ));
        section = section.push(label("Algotrading folder"));
        section = section.push(field(
            "/home/you/Algotrading",
            &self.algotrading,
            Message::AlgotradingChanged,
        ));
        section = section.push(label("Exporter scripts folder"));
        section = section.push(field(
            "The folder that holds export_batch.py",
            &self.scripts,
            Message::ScriptsChanged,
        ));

        let load_button = button(text("Load strategies").size(text_size::SMALL))
            .on_press_maybe((!self.loading && !self.running).then_some(Message::LoadPressed));
        section = section.push(row![load_button].spacing(8));
        if self.loading {
            section = section.push(small("Looking for exported strategies..."));
        } else if let Some(message) = &self.load_error {
            section = section.push(danger(message));
        } else if !self.strategies.is_empty() {
            section = section.push(small(format!(
                "{} strategy file(s) found for this dataset.",
                self.strategies.len()
            )));
        }

        let options: Vec<StrategyChoice> = self
            .strategies
            .iter()
            .enumerate()
            .map(|(index, strategy)| StrategyChoice {
                index,
                label: match &strategy.file {
                    Some(file) if file != &strategy.name => format!("{} ({file})", strategy.name),
                    _ => strategy.name.clone(),
                },
            })
            .collect();
        let selected = self
            .chosen
            .and_then(|index| options.iter().find(|choice| choice.index == index).cloned());
        let placeholder = if options.is_empty() {
            "Load strategies first"
        } else {
            "Choose a strategy"
        };
        section = section.push(
            pick_list(options, selected, Message::StrategyPicked)
                .placeholder(placeholder)
                .text_size(text_size::SMALL)
                .width(Length::Fill),
        );

        if let Some(strategy) = self.chosen_strategy() {
            section = section.push(small(
                "Each box takes a comma list, for example 7, 9, 12. Leave a box empty to keep the value in force.",
            ));
            let rows = self.parsed_rows();
            for (index, (name, space, in_force)) in strategy.params.iter().enumerate() {
                let value = self
                    .values
                    .get(index)
                    .map(String::as_str)
                    .unwrap_or_default();
                let mut setting = row![
                    container(label(name)).width(Length::Fixed(170.0)),
                    container(small(format!("now {}", value_text(in_force))))
                        .width(Length::Fixed(110.0)),
                    container(small(range_text(space))).width(Length::Fixed(150.0)),
                    text_input("keep", value)
                        .on_input(move |text| Message::ValueChanged { index, text })
                        .size(text_size::SMALL)
                        .width(Length::Fixed(120.0)),
                ]
                .spacing(8);
                if let Some(Err(message)) = rows.get(index) {
                    setting = setting.push(danger(message));
                }
                section = section.push(setting);
            }
        }

        let missing = self.missing(context);
        let (count, count_text) = self.count_line();
        if self.chosen.is_some() {
            let counted: Element<'_, Message> = if count.is_some() {
                small(count_text)
            } else {
                danger(&count_text)
            };
            section = section.push(counted);
        }
        for line in &missing {
            section = section.push(small(*line));
        }

        let can_export =
            !self.running && self.chosen.is_some() && count.is_some() && missing.is_empty();
        let export_button = button(text("Export these settings").size(text_size::SMALL))
            .on_press_maybe(can_export.then_some(Message::ExportPressed));
        let stop_button = button(text("Stop").size(text_size::SMALL))
            .on_press_maybe(self.running.then_some(Message::StopPressed));
        section = section.push(row![export_button, stop_button].spacing(8));

        if let Some(line) = &self.progress {
            section = section.push(small(line.clone()));
        }
        if let Some(status) = &self.status {
            section = section.push(small(status.clone()));
        }
        for message in self.messages.iter().take(SHOWN_MESSAGES) {
            section = section.push(small(message.clone()));
        }
        if self.messages.len() > SHOWN_MESSAGES {
            section = section.push(small(format!(
                "{} more not shown. See the summary file in the signals folder.",
                self.messages.len() - SHOWN_MESSAGES
            )));
        }
        section.into()
    }
}

async fn load_strategies(
    dir: PathBuf,
    candles: CandleFile,
) -> Result<Vec<ExportableStrategy>, String> {
    tokio::task::spawn_blocking(move || export_runner::exportable_strategies(&dir, &candles))
        .await
        .map_err(|_| {
            "Looking for exported strategies stopped unexpectedly. Press Load strategies again."
                .to_owned()
        })?
        .map_err(|err| err.to_string())
}

/// Runs the export on a blocking thread. Progress lines stream out as they
/// are reported; the cancel flag is polled by the runner.
fn export_sipper(
    job: ExportJob,
    cancel: Arc<AtomicBool>,
) -> impl Straw<ExportOutcome, String, String> {
    sipper(async move |mut progress| {
        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let worker = tokio::task::spawn_blocking(move || {
            export_runner::run_export(
                &job,
                |line| {
                    let _ = line_tx.send(line.to_owned());
                },
                || cancel.load(Ordering::Acquire),
            )
        });
        while let Some(line) = line_rx.recv().await {
            progress.send(line).await;
        }
        match worker.await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => {
                log::warn!("Python strategy export failed: {err}");
                Err(err.to_string())
            }
            Err(_) => Err("The export stopped unexpectedly. Try again.".to_owned()),
        }
    })
}

fn label<'a>(value: &str) -> Element<'a, Message> {
    text(value.to_owned()).size(text_size::SMALL).into()
}

fn small<'a>(value: impl Into<String>) -> Element<'a, Message> {
    text(value.into()).size(text_size::SMALL).into()
}

fn danger<'a>(value: &str) -> Element<'a, Message> {
    text(value.to_owned())
        .size(text_size::SMALL)
        .style(danger_text)
        .into()
}

fn danger_text(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(theme.extended_palette().danger.base.color),
    }
}

fn field<'a>(
    placeholder: &'static str,
    value: &'a str,
    on_input: fn(String) -> Message,
) -> Element<'a, Message> {
    text_input(placeholder, value)
        .on_input(on_input)
        .size(text_size::SMALL)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::research::dataset_io::DataMarket;
    use exchange::Timeframe;
    use serde_json::json;

    fn candles() -> CandleFile {
        CandleFile {
            path: PathBuf::from("/unused/BTCUSDT.feather"),
            pair: "BTC/USDT:USDT".to_owned(),
            symbol: "BTCUSDT".to_owned(),
            timeframe: Timeframe::H1,
            market: DataMarket::LinearPerp,
            size_bytes: 0,
            funding_path: None,
        }
    }

    fn context() -> Context {
        Context {
            signals_dir: Some(PathBuf::from("/unused/signals")),
            dataset: Some(candles()),
        }
    }

    fn strategy() -> ExportableStrategy {
        ExportableStrategy {
            name: "EmaTrend".to_owned(),
            file: Some("ema.py".to_owned()),
            pair: "BTC/USDT:USDT".to_owned(),
            timeframe: "1h".to_owned(),
            range_start: Some(1_704_067_200_000),
            params: vec![
                (
                    "ema_fast".to_owned(),
                    ParamSpace {
                        kind: "int".to_owned(),
                        low: Some(2.0),
                        high: Some(50.0),
                        options: None,
                        default: json!(9),
                    },
                    json!(7),
                ),
                (
                    "stoploss".to_owned(),
                    ParamSpace {
                        kind: "real".to_owned(),
                        low: Some(-1.0),
                        high: Some(0.0),
                        options: None,
                        default: json!(-0.1),
                    },
                    json!(-0.1),
                ),
            ],
            stoploss: -0.1,
        }
    }

    /// A panel with one loaded strategy, already picked and loaded for the
    /// test context.
    fn loaded_panel() -> ExportPanel {
        let mut panel = ExportPanel::default();
        panel.python = "/unused/python".to_owned();
        panel.algotrading = "/unused/algo".to_owned();
        panel.scripts = "/unused/scripts".to_owned();
        panel.strategies = vec![strategy()];
        panel.loaded_for = Some((PathBuf::from("/unused/signals"), dataset_key(&candles())));
        let _ = panel.update(
            Message::StrategyPicked(StrategyChoice {
                index: 0,
                label: "EmaTrend".to_owned(),
            }),
            &context(),
        );
        panel
    }

    fn type_into(panel: &mut ExportPanel, index: usize, text: &str) {
        let _ = panel.update(
            Message::ValueChanged {
                index,
                text: text.to_owned(),
            },
            &context(),
        );
    }

    #[test]
    fn load_says_what_is_missing_instead_of_failing_silently() {
        let mut panel = ExportPanel::default();
        let _ = panel.update(Message::LoadPressed, &Context::default());
        assert!(
            panel
                .load_error
                .as_deref()
                .unwrap_or_default()
                .contains("signals folder")
        );
        assert!(!panel.loading);
        let only_folder = Context {
            signals_dir: Some(PathBuf::from("/unused/signals")),
            dataset: None,
        };
        let _ = panel.update(Message::LoadPressed, &only_folder);
        assert!(
            panel
                .load_error
                .as_deref()
                .unwrap_or_default()
                .contains("Find data")
        );
    }

    #[test]
    fn a_stale_load_result_is_ignored() {
        let mut panel = ExportPanel::default();
        let _ = panel.update(Message::LoadPressed, &context());
        let old = panel.load_generation;
        let _ = panel.update(Message::LoadPressed, &context());
        let _ = panel.update(
            Message::Loaded {
                generation: old,
                result: Ok(vec![strategy()]),
            },
            &context(),
        );
        assert!(
            panel.strategies.is_empty(),
            "the superseded load must not fill the list"
        );
        assert!(panel.loading);
        let current = panel.load_generation;
        let _ = panel.update(
            Message::Loaded {
                generation: current,
                result: Ok(vec![strategy()]),
            },
            &context(),
        );
        assert_eq!(panel.strategies.len(), 1);
        assert!(!panel.loading);
    }

    #[test]
    fn an_empty_or_failed_load_shows_a_plain_reason() {
        let mut panel = ExportPanel::default();
        panel.loading = true;
        panel.load_generation = 1;
        let _ = panel.update(
            Message::Loaded {
                generation: 1,
                result: Ok(Vec::new()),
            },
            &context(),
        );
        assert!(
            panel
                .load_error
                .as_deref()
                .unwrap_or_default()
                .contains("export_signals.py")
        );
        panel.loading = true;
        let _ = panel.update(
            Message::Loaded {
                generation: 1,
                result: Err("the signals folder could not be read".to_owned()),
            },
            &context(),
        );
        assert_eq!(
            panel.load_error.as_deref(),
            Some("the signals folder could not be read")
        );
    }

    #[test]
    fn values_are_counted_and_bad_values_block_the_export() {
        let mut panel = loaded_panel();
        type_into(&mut panel, 0, "7, 9, 12");
        type_into(&mut panel, 1, "-0.1, -0.2");
        assert_eq!(panel.count_line().0, Some(6));
        assert_eq!(panel.count_line().1, "6 settings will be exported");

        type_into(&mut panel, 0, "7.5");
        assert_eq!(panel.count_line().0, None);
        let task = panel.update(Message::ExportPressed, &context());
        drop(task);
        assert!(!panel.running, "a bad value must not start an export");
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or_default()
                .contains("ema_fast")
        );
    }

    #[test]
    fn empty_boxes_keep_the_value_in_force_and_a_single_value_is_counted_as_one() {
        let mut panel = loaded_panel();
        type_into(&mut panel, 0, "");
        type_into(&mut panel, 1, "-0.3");
        assert_eq!(panel.count_line().0, Some(1));
        assert_eq!(panel.count_line().1, "1 setting will be exported");
        type_into(&mut panel, 1, "");
        assert_eq!(panel.count_line().0, None);
        assert!(panel.count_line().1.contains("at least one setting"));
    }

    #[test]
    fn more_variants_than_the_limit_are_refused_with_the_count() {
        let mut panel = loaded_panel();
        type_into(&mut panel, 0, "2, 3, 4, 5, 6, 7, 8, 9");
        type_into(
            &mut panel,
            1,
            "-0.1, -0.2, -0.3, -0.4, -0.5, -0.6, -0.7, -0.8, -0.9",
        );
        let (count, text) = panel.count_line();
        assert_eq!(count, None);
        assert!(text.contains("72 variants"), "{text}");
    }

    #[test]
    fn export_needs_the_folders_and_a_matching_load() {
        let mut panel = loaded_panel();
        type_into(&mut panel, 0, "7");
        panel.python = String::new();
        let _ = panel.update(Message::ExportPressed, &context());
        assert!(!panel.running);
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or_default()
                .contains("Python program")
        );

        panel.python = "/unused/python".to_owned();
        let other_dataset = Context {
            signals_dir: Some(PathBuf::from("/unused/signals")),
            dataset: Some(CandleFile {
                symbol: "ETHUSDT".to_owned(),
                ..candles()
            }),
        };
        let _ = panel.update(Message::ExportPressed, &other_dataset);
        assert!(!panel.running);
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or_default()
                .contains("Load strategies again")
        );
    }

    #[test]
    fn a_stale_progress_or_result_is_ignored() {
        let mut panel = loaded_panel();
        panel.running = true;
        panel.run_generation = 3;
        let _ = panel.update(
            Message::Progress {
                generation: 2,
                line: "1 of 4 done".to_owned(),
            },
            &context(),
        );
        assert_eq!(panel.progress, None);
        let _ = panel.update(
            Message::Finished {
                generation: 2,
                result: Ok(ExportOutcome::default()),
            },
            &context(),
        );
        assert!(
            panel.running,
            "an old result must not end the current export"
        );
        assert_eq!(panel.status, None);
    }

    #[test]
    fn progress_then_finish_reports_counts_and_reasons() {
        let mut panel = loaded_panel();
        panel.running = true;
        panel.run_generation = 1;
        let _ = panel.update(
            Message::Progress {
                generation: 1,
                line: "2 of 4 done".to_owned(),
            },
            &context(),
        );
        assert_eq!(panel.progress.as_deref(), Some("2 of 4 done"));
        let outcome = ExportOutcome {
            ok: 2,
            skipped: 1,
            failed: 1,
            messages: vec!["EmaTrend [ema_fast=2]: bad value".to_owned()],
        };
        let _ = panel.update(
            Message::Finished {
                generation: 1,
                result: Ok(outcome.clone()),
            },
            &context(),
        );
        assert!(!panel.running);
        assert_eq!(panel.progress, None);
        assert_eq!(
            panel.status.as_deref(),
            Some("2 exported, 1 failed, 1 skipped. Press Run research to test them.")
        );
        assert_eq!(panel.messages, outcome.messages);
    }

    #[test]
    fn a_failed_export_shows_its_error_and_keeps_the_values() {
        let mut panel = loaded_panel();
        type_into(&mut panel, 0, "7, 9");
        panel.running = true;
        panel.run_generation = 1;
        let _ = panel.update(
            Message::Finished {
                generation: 1,
                result: Err("The Python program was not found at /x.".to_owned()),
            },
            &context(),
        );
        assert!(!panel.running);
        assert_eq!(
            panel.status.as_deref(),
            Some("The Python program was not found at /x.")
        );
        assert_eq!(panel.values[0], "7, 9");
    }

    #[test]
    fn stop_ends_the_export_and_discards_its_later_result() {
        let mut panel = loaded_panel();
        let flag = Arc::new(AtomicBool::new(false));
        panel.cancel = Some(Arc::clone(&flag));
        panel.running = true;
        panel.run_generation = 4;
        let _ = panel.update(Message::StopPressed, &context());
        assert!(
            flag.load(Ordering::Acquire),
            "the child must be told to stop"
        );
        assert!(!panel.running);
        assert_eq!(panel.run_generation, 5);
        let _ = panel.update(
            Message::Finished {
                generation: 4,
                result: Ok(ExportOutcome {
                    ok: 3,
                    ..ExportOutcome::default()
                }),
            },
            &context(),
        );
        assert!(
            panel
                .status
                .as_deref()
                .unwrap_or_default()
                .starts_with("Stopped")
        );
    }

    #[test]
    fn closing_the_drawer_stops_a_running_export() {
        let mut panel = ExportPanel::default();
        let flag = Arc::new(AtomicBool::new(false));
        panel.cancel = Some(Arc::clone(&flag));
        panel.running = true;
        panel.stop();
        assert!(flag.load(Ordering::Acquire));
        assert!(!panel.running);
    }

    #[test]
    fn picking_a_strategy_resets_its_values() {
        let mut panel = loaded_panel();
        type_into(&mut panel, 0, "7, 9");
        let _ = panel.update(
            Message::StrategyPicked(StrategyChoice {
                index: 0,
                label: "EmaTrend".to_owned(),
            }),
            &context(),
        );
        assert_eq!(panel.values, vec![String::new(), String::new()]);
    }

    #[test]
    fn saved_paths_round_trip_and_an_old_file_restores_nothing() {
        let saved = SavedPaths {
            python: "/venv/bin/python".to_owned(),
            algotrading: "/algo".to_owned(),
            scripts: "/scripts".to_owned(),
        };
        let bytes = serde_json::to_vec(&saved).expect("serialises");
        let loaded: SavedPaths = serde_json::from_slice(&bytes).expect("loads");
        assert_eq!(loaded, saved);

        let old: SavedPaths = serde_json::from_slice(b"{}").expect("an empty object loads");
        assert_eq!(old, SavedPaths::default());

        let mut panel = ExportPanel::default();
        let scripts_default = panel.scripts.clone();
        panel.restore_paths(old);
        assert_eq!(
            panel.scripts, scripts_default,
            "missing paths keep the defaults"
        );
        panel.restore_paths(saved.clone());
        assert_eq!(panel.saved_paths(), saved);
    }

    #[test]
    fn the_scripts_folder_defaults_to_the_checkout_when_it_exists() {
        let panel = ExportPanel::default();
        let expected = Path::new(DEFAULT_SCRIPTS).is_dir();
        assert_eq!(!panel.scripts.is_empty(), expected);
    }

    #[test]
    fn plain_paths_are_not_rewritten() {
        assert_eq!(expand_home("/opt/python"), PathBuf::from("/opt/python"));
        assert_eq!(
            expand_home("relative/python"),
            PathBuf::from("relative/python")
        );
    }

    #[test]
    fn range_text_says_what_each_kind_accepts() {
        let int = ParamSpace {
            kind: "int".to_owned(),
            low: Some(2.0),
            high: Some(50.0),
            ..ParamSpace::default()
        };
        assert_eq!(range_text(&int), "whole number, 2 to 50");
        let options = ParamSpace {
            kind: "categorical".to_owned(),
            options: Some(vec![json!("fast"), json!("slow")]),
            ..ParamSpace::default()
        };
        assert_eq!(range_text(&options), "one of: fast, slow");
        let flag = ParamSpace {
            kind: "bool".to_owned(),
            ..ParamSpace::default()
        };
        assert_eq!(range_text(&flag), "true or false");
    }

    #[test]
    fn the_view_renders_closed_open_and_loaded_states() {
        let mut panel = ExportPanel::default();
        let _ = panel.view(&Context::default());
        let _ = panel.update(Message::Toggled, &Context::default());
        let _ = panel.view(&Context::default());
        let mut loaded = loaded_panel();
        loaded.open = true;
        type_into(&mut loaded, 0, "7, 9");
        let _ = loaded.view(&context());
    }
}
