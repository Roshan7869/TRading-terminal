//! Strategy signals from the Python worker, placed as PAPER orders.
//!
//! A background thread reads the worker's files every half second and passes
//! what it finds over a channel. On each tick the UI takes the newest candle of
//! each file, decides it with [`decide`] and carries the decision out on the
//! paper account in use. One link serves the whole app session: it is handed
//! over with the paper account when the layout changes, and only one layout
//! ever processes signals. Decided keys are kept per account: the live account's
//! in the settings file, a practice account's in memory only.
//! The only file access on the UI thread is loading and saving the settings.

use super::paper_desk::parse_dollars;
use super::{Dashboard, Message as DashboardMessage};
use crate::style;
use crate::widget::toast::Toast;
use data::live_signals::{
    AccountContext, ApprovalMode, Decision, ExitRuleKind, LiveCandle, LiveCandleEvent,
    LiveFileStatus, LiveInboxUpdate, LiveLinkSettings, LiveSession, LiveSignal, LiveSignalInbox,
    RefusalReason, StrategyApproval, StuckExitRecord, decide, entry_max_age_ms, exit_rule_hit,
    key_belongs_to, key_belongs_to_row, pair_matches_ticker, signal_key, worker_is_late,
};
use data::paper::{
    PaperEngine, PaperOrderRequest, PaperOrderSide, PaperPositionSide, PositionOwner,
};
use data::research::signals::{LookaheadStatus, SignalKind, SignalSide};
use exchange::{
    InstrumentId, TickerInfo, UnixMs,
    unit::{Price, Qty},
};
use iced::{
    Alignment, Element, Length,
    widget::{button, column, row, text, text_input},
};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

const SETTINGS_FILE: &str = "strategy-link.json";
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// Outcome lines kept on screen, newest first.
const OUTCOME_LINES: usize = 20;
/// Decided keys kept for a practice account, as the settings file keeps for live.
const PRACTICE_DECIDED_KEEP: usize = 500;
/// Said wherever entries are off but an open position still closes on its exit.
const EXIT_NOTE: &str =
    "New entries are not placed. A position it already opened still closes on its exit signal.";
/// Wait after a refused take-profit or trailing-stop close before the next try.
const RULE_EXIT_RETRY_MS: u64 = 5_000;
const MS_PER_MINUTE: u64 = 60_000;

/// Messages of the strategy section, wrapped as `Message::StrategyLink`.
#[derive(Debug, Clone)]
pub enum Message {
    FolderChanged(String),
    ApplyFolder,
    SizeChanged(String, String),
    ShowOnly(String),
    Paper(String),
    Remove(String),
}

/// Identifies one strategy on one pair and timeframe: `strategy|pair|timeframe`.
fn row_id(strategy: &str, pair: &str, timeframe: &str) -> String {
    format!("{strategy}|{pair}|{timeframe}")
}

fn session_row(session: &LiveSession) -> String {
    row_id(
        &session.strategy,
        &session.pair,
        &session.timeframe.to_string(),
    )
}

fn approval_row(approval: &StrategyApproval) -> String {
    row_id(&approval.strategy, &approval.pair, &approval.timeframe)
}

fn status_row(status: &LiveFileStatus) -> Option<String> {
    Some(row_id(
        status.strategy.as_deref()?,
        status.pair.as_deref()?,
        &status.timeframe?.to_string(),
    ))
}

/// The account signals are placed on: the live one, or a practice account for
/// replay or demo data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Account {
    #[default]
    Live,
    Practice,
}

/// Whether a new candle can be processed now. Paused states show a plain reason.
fn blocked_reason(initialized: bool, replay: bool) -> Option<&'static str> {
    if !initialized {
        Some("Start a paper session first. Signals are not acted on until it is started.")
    } else if replay {
        Some("Paused during replay")
    } else {
        None
    }
}

/// Reads the worker's files on its own thread. Dropping it stops the thread.
#[derive(Debug)]
struct Worker {
    stop: Arc<AtomicBool>,
    updates: mpsc::Receiver<Result<LiveInboxUpdate, String>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn spawn_worker(folder: PathBuf) -> Worker {
    // A bounded channel: a link nobody drains keeps at most one update waiting.
    let (sender, updates) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut inbox = LiveSignalInbox::new(folder);
        while !flag.load(Ordering::Relaxed) {
            let now = UnixMs::now().as_u64();
            let result = inbox.poll(now).map_err(|error| error.to_string());
            if sender.send(result).is_err() {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    });
    Worker { stop, updates }
}

/// One line of the outcome list.
#[derive(Debug, Clone)]
struct Outcome {
    line: String,
}

/// A strategy exit that did not go through. It stays until its position is flat
/// or no longer the strategy's. While it is open and still the strategy's, it is
/// a warning. Kept per account; the live one is saved in the settings file.
#[derive(Debug, Clone)]
struct StuckExit {
    strategy: String,
    pair: String,
    /// Display name of the timeframe, such as "1h".
    timeframe: String,
    /// Side of the exit signal, which is also the side of the position it failed to close.
    side: SignalSide,
    instrument: Option<InstrumentId>,
    /// Plain-English reason the exit is not done.
    reason: String,
    /// The position is open and still owned by the strategy.
    open: bool,
}

impl StuckExit {
    fn record(&self) -> StuckExitRecord {
        StuckExitRecord {
            strategy: self.strategy.clone(),
            pair: self.pair.clone(),
            timeframe: self.timeframe.clone(),
            side: self.side,
            reason: self.reason.clone(),
        }
    }

    fn from_record(record: &StuckExitRecord) -> Self {
        Self {
            strategy: record.strategy.clone(),
            pair: record.pair.clone(),
            timeframe: record.timeframe.clone(),
            side: record.side,
            instrument: None,
            reason: record.reason.clone(),
            open: false,
        }
    }

    fn row(&self) -> String {
        row_id(&self.strategy, &self.pair, &self.timeframe)
    }
}

/// A market close sent in parts: how many orders went out for one exit signal,
/// and the position units when the first one went out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CloseRun {
    sent: u32,
    start_units: i64,
}

/// Client key of one close order: the signal's key, then `|r2`, `|r3`... for the retries.
fn close_attempt_key(key: &str, sent: u32) -> String {
    if sent == 0 {
        key.to_owned()
    } else {
        format!("{key}|r{}", sent + 1)
    }
}

/// A take-profit or trailing-stop exit that was hit and is not done yet. It stays
/// until the position is flat, even if the price moves back.
#[derive(Debug, Clone)]
struct RuleExit {
    kind: ExitRuleKind,
    /// Key of the first close order of this exit.
    key: String,
    /// The close in progress: how many orders went out, and the units at the start.
    run: CloseRun,
    /// After a refused order, no new try before this time.
    retry_after: Option<UnixMs>,
}

/// Client key of a take-profit or trailing-stop close: a signal-style key with
/// the opening time of the position and `roi` or `trailing` as the last part.
fn rule_exit_key(
    session: &LiveSession,
    opened_at: u64,
    side: SignalSide,
    kind: ExitRuleKind,
) -> String {
    let version = session.version.get(..12).unwrap_or(&session.version);
    let kind = match kind {
        ExitRuleKind::Roi => "roi",
        ExitRuleKind::TrailingStop => "trailing",
    };
    format!(
        "sig1|{}|{version}|{}|{}|{opened_at}|{}|{kind}",
        session.strategy,
        session.pair,
        session.timeframe,
        side_word(side),
    )
}

/// Strategy link state: settings, worker files, the candle still to decide per
/// file and the last outcomes.
#[derive(Debug, Default)]
pub struct StrategyLink {
    settings_path: Option<PathBuf>,
    settings: LiveLinkSettings,
    /// Why the settings file could not be read. Saving stays off until it is fixed.
    settings_problem: Option<String>,
    folder_input: String,
    /// Problem with the folder, shown above the rows.
    notice: Option<String>,
    /// Why the last save failed. Shown until a save succeeds.
    save_problem: Option<String>,
    worker: Option<Worker>,
    files: Vec<LiveFileStatus>,
    /// Newest candle of each file that still has signals to decide.
    pending: BTreeMap<PathBuf, LiveCandleEvent>,
    /// Latest session of each row, for the exits that are not applied.
    sessions: BTreeMap<String, LiveSession>,
    /// USD size text typed on each row.
    sizes: BTreeMap<String, String>,
    outcomes: VecDeque<Outcome>,
    /// The account signals are placed on now; `None` until the first tick.
    account: Option<Account>,
    /// Decided keys of the practice account. Memory only.
    practice_decided: Vec<String>,
    /// Exits of the live account that did not go through, by row. Saved in the settings file.
    stuck: BTreeMap<String, StuckExit>,
    /// Exits of the practice account that did not go through, by row. Memory only.
    practice_stuck: BTreeMap<String, StuckExit>,
    /// Exits sent in parts and not yet finished, by signal key.
    closes: BTreeMap<String, CloseRun>,
    /// Newest candle of each row, for the entry check of a take-profit exit.
    newest_candles: BTreeMap<String, LiveCandle>,
    /// Take-profit and trailing-stop exits of the live account, by row. Memory only.
    rule_exits: BTreeMap<String, RuleExit>,
    /// The same for the practice account.
    practice_rule_exits: BTreeMap<String, RuleExit>,
}

impl StrategyLink {
    /// Reads the settings file. An unreadable file means nothing is approved.
    pub fn open(path: PathBuf) -> Self {
        let (settings, error) = LiveLinkSettings::load_or_default(&path);
        let stuck = settings
            .stuck
            .iter()
            .map(|record| {
                let stuck = StuckExit::from_record(record);
                (stuck.row(), stuck)
            })
            .collect();
        Self {
            folder_input: settings
                .folder
                .as_ref()
                .map(|folder| folder.display().to_string())
                .unwrap_or_default(),
            settings_path: Some(path),
            settings_problem: error.map(|error| error.to_string()),
            settings,
            stuck,
            ..Self::default()
        }
    }

    /// Loads the settings from the app data folder the first time it is needed.
    fn ensure_open(&mut self) {
        if self.settings_path.is_none() {
            *self = Self::open(data::data_path(Some(SETTINGS_FILE)));
        }
    }

    fn approval_for(&self, row: &str) -> Option<&StrategyApproval> {
        self.settings
            .approvals
            .iter()
            .find(|approval| approval_row(approval) == row)
    }

    fn start_worker(&mut self) {
        // Dropping the old worker stops its thread before the new folder is read.
        self.worker = None;
        if let Some(folder) = self.settings.folder.clone() {
            self.worker = Some(spawn_worker(folder));
        }
    }

    /// Takes what the worker has sent since the last tick. Candles are kept
    /// only while the paper account can act on them.
    fn receive(&mut self, now: UnixMs, accepting: bool) {
        if self.worker.is_none() && self.settings.folder.is_some() {
            self.start_worker();
        }
        let received: Vec<_> = match &self.worker {
            Some(worker) => worker.updates.try_iter().collect(),
            None => Vec::new(),
        };
        for result in received {
            match result {
                Ok(update) => self.absorb(update, accepting, now),
                Err(problem) => {
                    self.notice = Some(format!("The strategy folder could not be read: {problem}"));
                }
            }
        }
    }

    fn absorb(&mut self, update: LiveInboxUpdate, accepting: bool, now: UnixMs) {
        self.files = update.files;
        for event in update.candles {
            let row = session_row(&event.session);
            self.newest_candles
                .insert(row.clone(), event.candle.clone());
            self.sessions.insert(row, event.session.clone());
            if !accepting {
                continue;
            }
            self.supersede(&event.path, now);
            if !event.candle.signals.is_empty() {
                self.pending.insert(event.path.clone(), event);
            }
        }
    }

    /// A newer candle replaces the pending one of its file. Its undecided
    /// signals get a final line, because they can no longer be acted on.
    fn supersede(&mut self, path: &Path, now: UnixMs) {
        let Some(old) = self.pending.remove(path) else {
            return;
        };
        for (label, key, kind) in signal_labels(&old) {
            if self.decided(&key) {
                continue;
            }
            let text = match kind {
                SignalKind::Entry => {
                    "not placed: a newer candle arrived before it could be acted on"
                }
                SignalKind::Exit => {
                    "exit not done: a newer candle arrived before it could be acted on"
                }
            };
            if kind == SignalKind::Exit
                && let Some(side) = signal_side_of(&old, &key)
            {
                // Kept only while the position is still open and the strategy's; see check_stuck_exits.
                self.mark_stuck(
                    &old.session,
                    side,
                    None,
                    "a newer candle arrived before it could be acted on",
                );
            }
            self.finish(key, now, label, text.to_owned());
        }
    }

    /// Whether a signal already got its one final outcome on the account in use.
    fn decided(&self, key: &str) -> bool {
        match self.account.unwrap_or_default() {
            Account::Live => self.settings.has_decided(key),
            Account::Practice => self.practice_decided.iter().any(|known| known == key),
        }
    }

    fn remember(&mut self, key: String) {
        match self.account.unwrap_or_default() {
            Account::Live => self.settings.remember_decided(key),
            Account::Practice => {
                self.practice_decided.push(key);
                let excess = self
                    .practice_decided
                    .len()
                    .saturating_sub(PRACTICE_DECIDED_KEEP);
                self.practice_decided.drain(..excess);
            }
        }
    }

    /// Records the one final outcome of a signal.
    fn finish(&mut self, key: String, now: UnixMs, label: String, text: String) {
        let live = self.account.unwrap_or_default() == Account::Live;
        self.closes.remove(&key);
        self.remember(key);
        self.outcomes.push_front(Outcome {
            line: format!("{} · {label}: {text}", utc(now)),
        });
        self.outcomes.truncate(OUTCOME_LINES);
        if live {
            self.save();
        }
    }

    /// The stuck exits of the account in use.
    fn stuck_now(&self) -> &BTreeMap<String, StuckExit> {
        match self.account.unwrap_or_default() {
            Account::Live => &self.stuck,
            Account::Practice => &self.practice_stuck,
        }
    }

    fn stuck_now_mut(&mut self) -> &mut BTreeMap<String, StuckExit> {
        match self.account.unwrap_or_default() {
            Account::Live => &mut self.stuck,
            Account::Practice => &mut self.practice_stuck,
        }
    }

    /// The take-profit and trailing-stop exits of the account in use.
    fn rule_exits_now(&self) -> &BTreeMap<String, RuleExit> {
        match self.account.unwrap_or_default() {
            Account::Live => &self.rule_exits,
            Account::Practice => &self.practice_rule_exits,
        }
    }

    fn rule_exits_now_mut(&mut self) -> &mut BTreeMap<String, RuleExit> {
        match self.account.unwrap_or_default() {
            Account::Live => &mut self.rule_exits,
            Account::Practice => &mut self.practice_rule_exits,
        }
    }

    /// Records that a strategy exit did not go through on the account in use. The
    /// row stays until its position is flat or no longer the strategy's; see
    /// `Dashboard::check_stuck_exits`.
    fn mark_stuck(
        &mut self,
        session: &LiveSession,
        side: SignalSide,
        instrument: Option<InstrumentId>,
        reason: &str,
    ) {
        let row = session_row(session);
        let stuck = self
            .stuck_now_mut()
            .entry(row.clone())
            .or_insert_with(|| StuckExit {
                strategy: session.strategy.clone(),
                pair: session.pair.clone(),
                timeframe: session.timeframe.to_string(),
                side,
                instrument: None,
                reason: String::new(),
                open: false,
            });
        let before = stuck.reason.clone();
        if instrument.is_some() {
            stuck.instrument = instrument;
        }
        stuck.reason = reason.to_owned();
        if before != reason {
            self.save_live_stuck();
        }
    }

    /// Writes the live account's stuck exits to the settings file.
    fn save_live_stuck(&mut self) {
        if self.account.unwrap_or_default() != Account::Live {
            return;
        }
        self.settings.stuck = self.stuck.values().map(StuckExit::record).collect();
        self.save();
    }

    /// The account in use changed: pending candles are dropped and the reader
    /// starts over, so the newest candle is judged afresh for that account.
    pub(super) fn use_account(&mut self, account: Account) {
        match self.account {
            Some(current) if current == account => {}
            Some(_) => {
                self.account = Some(account);
                self.restart_reader();
            }
            None => self.account = Some(account),
        }
    }

    /// A new practice account has no practice decisions.
    pub(super) fn practice_reset(&mut self) {
        self.practice_decided.clear();
        self.practice_rule_exits.clear();
        self.restart_reader();
    }

    fn restart_reader(&mut self) {
        self.pending.clear();
        self.closes.clear();
        // The next receive starts a new reader; its first poll returns the newest candle again.
        self.worker = None;
    }

    fn save(&mut self) {
        let Some(path) = self.settings_path.clone() else {
            return;
        };
        if self.settings_problem.is_some() {
            self.save_problem = Some(
                "Not saved: the settings file could not be read, so it is left as it is. Fix or remove it, then restart."
                    .to_owned(),
            );
            return;
        }
        self.save_problem = self
            .settings
            .save(&path)
            .err()
            .map(|error| format!("Settings not saved: {error}"));
    }

    /// Processes the folder and approval changes that the user made.
    fn update(&mut self, message: Message, now: UnixMs) {
        self.ensure_open();
        let result = match message {
            Message::FolderChanged(value) => {
                self.folder_input = value;
                Ok(())
            }
            Message::ApplyFolder => self.apply_folder(),
            Message::SizeChanged(row, value) => {
                self.sizes.insert(row, value);
                Ok(())
            }
            Message::ShowOnly(row) => self.approve(&row, ApprovalMode::ShowOnly, now),
            Message::Paper(row) => self.approve(&row, ApprovalMode::Paper, now),
            Message::Remove(row) => {
                self.settings
                    .approvals
                    .retain(|approval| approval_row(approval) != row);
                self.save();
                Ok(())
            }
        };
        self.notice = result.err();
    }

    fn apply_folder(&mut self) -> Result<(), String> {
        let typed = self.folder_input.trim();
        let folder = (!typed.is_empty()).then(|| PathBuf::from(typed));
        if let Some(folder) = &folder
            && !folder.is_dir()
        {
            return Err(
                "This folder does not exist. Enter the folder the worker writes its .live.jsonl files to."
                    .to_owned(),
            );
        }
        self.settings.folder = folder;
        self.files.clear();
        self.start_worker();
        self.save();
        Ok(())
    }

    /// Approves the strategy on `row`. Refused while its look-ahead is not clean.
    fn approve(&mut self, row: &str, mode: ApprovalMode, now: UnixMs) -> Result<(), String> {
        // The freshest file of the row is the one whose candles are acted on.
        let status = self
            .files
            .iter()
            .filter(|status| status_row(status).as_deref() == Some(row))
            .max_by_key(|status| status.last_candle_time)
            .ok_or("No worker file for this strategy yet.")?;
        let lookahead = status
            .lookahead
            .ok_or("The worker has not sent its settings yet.")?;
        if lookahead != LookaheadStatus::Clean {
            return Err(format!(
                "Approval refused: the look-ahead check is {}. Only a strategy whose look-ahead check is clean can be approved.",
                lookahead_text(lookahead)
            ));
        }
        if let Some(reason) = status.entry_block {
            return Err(refusal_text(
                reason,
                None,
                status.pair.as_deref().unwrap_or_default(),
            ));
        }
        let notional_cents = parse_dollars(self.sizes.get(row).map_or("", String::as_str))?
            .filter(|cents| *cents > 0)
            .ok_or("Type a USD size per entry first.")?;
        let approval = StrategyApproval {
            strategy: status.strategy.clone().unwrap_or_default(),
            pair: status.pair.clone().unwrap_or_default(),
            timeframe: status
                .timeframe
                .map(|tf| tf.to_string())
                .unwrap_or_default(),
            version: status.version.clone().unwrap_or_default(),
            mode,
            notional_cents,
            approved_at: now.as_u64(),
        };
        self.settings
            .approvals
            .retain(|known| approval_row(known) != row);
        self.settings.approvals.push(approval);
        self.save();
        Ok(())
    }
}

fn lookahead_text(status: LookaheadStatus) -> &'static str {
    match status {
        LookaheadStatus::Clean => "clean",
        LookaheadStatus::Biased => "failed (the backtest used future prices)",
        LookaheadStatus::Unchecked => "not run yet",
    }
}

/// Labels and keys of the distinct (side, kind) signals of a pending candle.
fn signal_labels(event: &LiveCandleEvent) -> Vec<(String, String, SignalKind)> {
    let mut seen: Vec<(SignalSide, SignalKind)> = Vec::new();
    let mut labels = Vec::new();
    for signal in &event.candle.signals {
        if seen.contains(&(signal.side, signal.kind)) {
            continue;
        }
        seen.push((signal.side, signal.kind));
        labels.push((
            signal_label(&event.session, signal),
            signal_key(&event.session, &event.candle, signal),
            signal.kind,
        ));
    }
    labels
}

fn signal_label(session: &LiveSession, signal: &LiveSignal) -> String {
    format!(
        "{} {} {} {} {}",
        session.strategy,
        session.pair,
        session.timeframe,
        side_word(signal.side),
        kind_word(signal.kind)
    )
}

fn side_word(side: SignalSide) -> &'static str {
    match side {
        SignalSide::Long => "long",
        SignalSide::Short => "short",
    }
}

fn kind_word(kind: SignalKind) -> &'static str {
    match kind {
        SignalKind::Entry => "entry",
        SignalKind::Exit => "exit",
    }
}

/// Side of the signal with `key` on a candle.
fn signal_side_of(event: &LiveCandleEvent, key: &str) -> Option<SignalSide> {
    event
        .candle
        .signals
        .iter()
        .find(|signal| signal_key(&event.session, &event.candle, signal) == key)
        .map(|signal| signal.side)
}

/// Side of the open position on `instrument`, if any.
fn open_side(engine: &PaperEngine, instrument: InstrumentId) -> Option<SignalSide> {
    engine
        .live_positions()
        .iter()
        .find(|p| p.instrument == instrument && p.side != PaperPositionSide::Flat)
        .map(|p| match p.side {
            PaperPositionSide::Short => SignalSide::Short,
            _ => SignalSide::Long,
        })
}

/// Side of an exit that is the strategy's own open position: the only exits that can be stuck.
fn owned_exit_side(
    event: &LiveCandleEvent,
    judgement: &Judgement,
    key: &str,
) -> Option<SignalSide> {
    signal_side_of(event, key).filter(|side| judgement.owned_side == Some(*side))
}

/// The order side that closes a position on `side`.
fn close_order_side(side: SignalSide) -> PaperOrderSide {
    match side {
        SignalSide::Long => PaperOrderSide::Sell,
        SignalSide::Short => PaperOrderSide::Buy,
    }
}

/// Outcome of a close that left `left` of the `start` units open.
fn partial_text(start: i64, left: i64) -> String {
    format!(
        "closed {} of {}, {} not filled yet",
        qty_text(start - left),
        qty_text(start),
        qty_text(left)
    )
}

fn decision_key(decision: &Decision) -> &str {
    match decision {
        Decision::PlaceEntry { key, .. }
        | Decision::CloseOwn { key }
        | Decision::ShowOnly { key, .. }
        | Decision::Refuse { key, .. } => key,
    }
}

/// What the account and the market said about one pending candle.
struct Judgement {
    ticker: Option<TickerInfo>,
    price: Option<f64>,
    /// Side of the open position when it is the strategy's own; `None` otherwise.
    owned_side: Option<SignalSide>,
    decisions: Vec<Decision>,
}

impl Judgement {
    fn instrument(&self) -> Option<InstrumentId> {
        self.ticker.map(|ticker| ticker.instrument_id())
    }
}

/// What carrying out one decision gave: the outcome line, and whether the exit
/// did not go through yet, so the same candle is tried again on the next tick.
/// `run` is the close still in progress when it is retried.
struct Carried {
    text: String,
    retry: bool,
    run: Option<CloseRun>,
}

impl Carried {
    fn done(text: String) -> Self {
        Self {
            text,
            retry: false,
            run: None,
        }
    }

    fn waiting(text: String, run: CloseRun) -> Self {
        Self {
            text,
            retry: true,
            run: Some(run),
        }
    }
}

/// Result of recording one submit with the paper engine.
enum Recorded {
    Placed,
    Refused(String),
}

/// The reason part of an outcome line, for a warning.
fn exit_reason(text: &str) -> String {
    text.trim_start_matches("exit not done: ").to_owned()
}

/// Whether a decision waits for a price that is not there yet. Waiting ends
/// once the candle is too old for the kind of signal.
fn must_wait(
    decision: &Decision,
    judgement: &Judgement,
    event: &LiveCandleEvent,
    now: UnixMs,
) -> bool {
    let timeframe = event.session.timeframe;
    let age = now.as_u64().saturating_sub(event.candle.close_time);
    let window = match decision {
        Decision::CloseOwn { .. }
        | Decision::Refuse {
            kind: SignalKind::Exit,
            ..
        } => timeframe.to_milliseconds(),
        _ => entry_max_age_ms(timeframe),
    };
    let transient = match decision {
        Decision::Refuse {
            reason: RefusalReason::PriceUnknown | RefusalReason::InFuture,
            ..
        } => true,
        Decision::CloseOwn { .. } => judgement.price.is_none(),
        _ => false,
    };
    transient && age <= window
}

/// Plain-English text for a refusal, naming the chart when there is none.
fn refusal_text(reason: RefusalReason, ticker: Option<&TickerInfo>, pair: &str) -> String {
    match (reason, ticker) {
        (RefusalReason::PriceUnknown, None) => {
            format!("no live price: open a chart of {pair} first")
        }
        _ => reason.to_string(),
    }
}

/// Order quantity in order units: notional over price (and contract size),
/// rounded down to the lot. Zero when the notional does not buy one lot.
fn order_qty(notional_cents: i64, price: f64, contract_size: f64, ticker: &TickerInfo) -> Qty {
    let units_wanted = notional_cents as f64 / 100.0 / price / contract_size;
    let rounded = Qty::from_f64(units_wanted);
    let mut units = rounded.units;
    if rounded.to_f64() > units_wanted {
        units -= 1;
    }
    let lot = Qty::min_qty_units(ticker.min_qty);
    Qty::from_units(units - units.rem_euclid(lot))
}

fn utc(time: UnixMs) -> String {
    time.format_utc("%Y-%m-%d %H:%M:%S UTC")
        .unwrap_or_else(|| "time unknown".to_owned())
}

impl Dashboard {
    /// Live price of `ticker`, refreshed the way a ticket refreshes it. A stale
    /// price counts as no price.
    fn fresh_mark(&mut self, ticker: TickerInfo, now: UnixMs) -> Option<f64> {
        let instrument = ticker.instrument_id();
        let scanner = self.paper_scanner_snapshot(instrument);
        self.seed_paper_quote_from_charts(ticker, scanner.as_ref(), None);
        if self.paper.stale_price(instrument, now).is_some() {
            return None;
        }
        let mark = self
            .paper
            .engine()?
            .market_marks()
            .get(&instrument)?
            .mark
            .to_f64();
        (mark.is_finite() && mark > 0.0).then_some(mark)
    }

    /// Routes one message of the strategy section.
    pub(super) fn strategy_link_update(&mut self, message: Message) {
        let mut link = std::mem::take(&mut self.paper_accounts.strategies);
        link.update(message, UnixMs::now());
        self.paper_accounts.strategies = link;
    }

    /// Called once a second for the active layout, from the intel tick, so
    /// signals are processed even when no frame is drawn. Returns the
    /// notifications to show.
    pub fn strategy_link_tick(&mut self, now: UnixMs) -> Vec<Toast> {
        self.sync_paper_account();
        let tickers = self.pane_tickers();
        self.strategy_link_tick_with(now, &tickers)
    }

    /// The tick with the instruments of the open panes given by the caller.
    fn strategy_link_tick_with(&mut self, now: UnixMs, tickers: &[TickerInfo]) -> Vec<Toast> {
        // The account in use must be the right one before any signal is judged.
        self.sync_paper_account();
        let mut link = std::mem::take(&mut self.paper_accounts.strategies);
        let accepting = self.paper.is_initialized();
        if accepting {
            link.ensure_open();
        }
        let account = if self.paper.is_live_account() {
            Account::Live
        } else {
            Account::Practice
        };
        link.use_account(account);
        link.receive(now, accepting);
        let finished = if blocked_reason(accepting, self.replay_session().is_active()).is_none() {
            let rule_exits = self.strategy_rule_exits(&mut link, now, tickers);
            rule_exits + self.strategy_link_process(&mut link, now, tickers)
        } else {
            0
        };
        let toasts = self.check_stuck_exits(&mut link, tickers);
        self.paper_accounts.strategies = link;
        if finished > 0 {
            self.push_paper_markers_to_charts();
            self.paper.mark_edited();
            self.autosave_paper_journal(std::time::Instant::now());
        }
        toasts
    }

    /// Decides every pending candle, oldest signal first, and returns how
    /// many signals got their final outcome.
    fn strategy_link_process(
        &mut self,
        link: &mut StrategyLink,
        now: UnixMs,
        tickers: &[TickerInfo],
    ) -> usize {
        let mut finished = 0;
        let files: Vec<PathBuf> = link.pending.keys().cloned().collect();
        for file in files {
            while let Some(event) = link.pending.get(&file).cloned() {
                let judgement = self.judge(link, &event, now, tickers);
                let next = judgement
                    .decisions
                    .iter()
                    .find(|decision| !link.decided(decision_key(decision)))
                    .cloned();
                let Some(decision) = next else {
                    link.pending.remove(&file);
                    break;
                };
                let key = decision_key(&decision).to_owned();
                let owned = owned_exit_side(&event, &judgement, &key);
                if must_wait(&decision, &judgement, &event, now) {
                    if let (Decision::CloseOwn { .. }, Some(side)) = (&decision, owned) {
                        link.mark_stuck(
                            &event.session,
                            side,
                            judgement.instrument(),
                            "waiting for a live price",
                        );
                    }
                    break;
                }
                let run = link.closes.get(&key).copied();
                let carried = self.carry_out(&decision, &judgement, &event, now, run);
                if let Some(side) = owned {
                    link.mark_stuck(
                        &event.session,
                        side,
                        judgement.instrument(),
                        &exit_reason(&carried.text),
                    );
                }
                if carried.retry {
                    // A failed, rejected or partial exit is tried again on the next tick, until it is too old.
                    if let Some(run) = carried.run {
                        link.closes.insert(key, run);
                    }
                    break;
                }
                let signal_label = signal_labels(&event)
                    .into_iter()
                    .find(|(_, label_key, _)| *label_key == key)
                    .map_or_else(String::new, |(label, _, _)| label);
                link.finish(key, now, signal_label, carried.text);
                finished += 1;
            }
        }
        finished
    }

    /// Closes the open positions that their strategy's take-profit or trailing stop
    /// has reached on the live price. Runs on each tick before the candle signals.
    fn strategy_rule_exits(
        &mut self,
        link: &mut StrategyLink,
        now: UnixMs,
        tickers: &[TickerInfo],
    ) -> usize {
        let mut finished = 0;
        let sessions: Vec<LiveSession> = link
            .sessions
            .values()
            .filter(|session| session.exit_rules.is_some())
            .cloned()
            .collect();
        for session in sessions {
            let row = session_row(&session);
            let Some(ticker) = tickers
                .iter()
                .copied()
                .find(|ticker| pair_matches_ticker(&session.pair, ticker))
            else {
                continue;
            };
            let instrument = ticker.instrument_id();
            let side = self.paper.engine().and_then(|engine| {
                let owner =
                    engine.position_key_owner(instrument, |key| key_belongs_to(key, &session));
                matches!(owner, PositionOwner::Keyed { .. })
                    .then(|| open_side(engine, instrument))
                    .flatten()
            });
            let Some(side) = side else {
                // Flat, or not the strategy's own: nothing of this row is pending.
                link.rule_exits_now_mut().remove(&row);
                continue;
            };
            // A signal exit sent in parts goes on by itself.
            if link.closes.keys().any(|key| key_belongs_to(key, &session)) {
                continue;
            }
            let mut exit = match link.rule_exits_now().get(&row).cloned() {
                Some(exit) => exit,
                None => {
                    let Some((kind, opened_at)) =
                        self.rule_exit_hit(link, &session, ticker, side, now)
                    else {
                        continue;
                    };
                    let exit = self.start_rule_exit(&session, opened_at, side, kind, instrument);
                    link.rule_exits_now_mut().insert(row.clone(), exit.clone());
                    exit
                }
            };
            if exit
                .retry_after
                .is_some_and(|at| now.as_u64() < at.as_u64())
            {
                continue;
            }
            let carried = self.close_own(
                &exit.key,
                Some(exit.run),
                ticker,
                &session.strategy,
                now,
                u64::MAX,
            );
            link.mark_stuck(
                &session,
                side,
                Some(instrument),
                &exit_reason(&carried.text),
            );
            if carried.retry {
                exit.run = carried.run.unwrap_or(exit.run);
                exit.retry_after = carried
                    .text
                    .starts_with("exit not done:")
                    .then(|| UnixMs::new(now.as_u64() + RULE_EXIT_RETRY_MS));
                link.rule_exits_now_mut().insert(row, exit);
                continue;
            }
            link.rule_exits_now_mut().remove(&row);
            let what = match exit.kind {
                ExitRuleKind::Roi => "take-profit (minimal_roi)",
                ExitRuleKind::TrailingStop => "trailing stop",
            };
            let label = format!("{} {}", session.strategy, session.pair);
            link.finish(
                exit.key,
                now,
                label,
                format!("{what} reached, closed the position"),
            );
            finished += 1;
        }
        finished
    }

    /// The take-profit or trailing stop that the open position has reached on
    /// the live price, with the time it opened. The price is the side that closes
    /// the position, and the peak is the best price since the open.
    fn rule_exit_hit(
        &mut self,
        link: &StrategyLink,
        session: &LiveSession,
        ticker: TickerInfo,
        side: SignalSide,
        now: UnixMs,
    ) -> Option<(ExitRuleKind, u64)> {
        let rules = session.exit_rules.as_ref()?;
        let instrument = ticker.instrument_id();
        let range = self.paper.engine()?.open_position_range(instrument)?;
        let mark = self.fresh_mark(ticker, now)?;
        let engine = self.paper.engine()?;
        let quote = engine.market_marks().get(&instrument);
        let closing = match side {
            SignalSide::Long => quote.and_then(|quote| quote.bid),
            SignalSide::Short => quote.and_then(|quote| quote.ask),
        }
        .map(|price| price.to_f64())
        .filter(|price| price.is_finite() && *price > 0.0)
        .unwrap_or(mark);
        let fee = f64::from(engine.config().taker_fee_bps) / 10_000.0;
        let opened_at = range.opened_at.as_u64();
        let minutes = now.as_u64().saturating_sub(opened_at) / MS_PER_MINUTE;
        let peak = match side {
            SignalSide::Long => range.high,
            SignalSide::Short => range.low,
        }
        .to_f64();
        let entry_signal_now =
            link.newest_candles
                .get(&session_row(session))
                .is_some_and(|candle| {
                    now.as_u64().saturating_sub(candle.close_time)
                        <= session.timeframe.to_milliseconds()
                        && candle
                            .signals
                            .iter()
                            .any(|signal| signal.kind == SignalKind::Entry && signal.side == side)
                });
        exit_rule_hit(
            rules,
            side,
            range.avg_entry.to_f64(),
            peak,
            closing,
            minutes,
            fee,
            entry_signal_now,
        )
        .map(|kind| (kind, opened_at))
    }

    /// A new take-profit or trailing-stop close. A key that was already used
    /// returns its old order, so the close starts at the first unused attempt.
    fn start_rule_exit(
        &self,
        session: &LiveSession,
        opened_at: u64,
        side: SignalSide,
        kind: ExitRuleKind,
        instrument: InstrumentId,
    ) -> RuleExit {
        let key = rule_exit_key(session, opened_at, side, kind);
        let mut sent = 0;
        if let Some(engine) = self.paper.engine() {
            while engine
                .client_order_id(&close_attempt_key(&key, sent))
                .is_some()
            {
                sent += 1;
            }
        }
        RuleExit {
            kind,
            key,
            run: CloseRun {
                sent,
                start_units: self.open_units(instrument),
            },
            retry_after: None,
        }
    }

    /// Clears the stuck exits of the account in use whose position is flat or no
    /// longer the strategy's, and says once for each one whose position is still
    /// open and the strategy's.
    fn check_stuck_exits(&self, link: &mut StrategyLink, tickers: &[TickerInfo]) -> Vec<Toast> {
        let mut toasts = Vec::new();
        let Some(engine) = self.paper.engine() else {
            return toasts;
        };
        let mut cleared = false;
        link.stuck_now_mut().retain(|_, stuck| {
            let instrument = stuck.instrument.or_else(|| {
                tickers
                    .iter()
                    .find(|ticker| pair_matches_ticker(&stuck.pair, ticker))
                    .map(|ticker| ticker.instrument_id())
            });
            let Some(instrument) = instrument else {
                return true;
            };
            stuck.instrument = Some(instrument);
            let owner = engine.position_key_owner(instrument, |key| {
                key_belongs_to_row(key, &stuck.strategy, &stuck.pair, &stuck.timeframe)
            });
            let open_on_side = matches!(owner, PositionOwner::Keyed { .. })
                && open_side(engine, instrument) == Some(stuck.side);
            if !open_on_side {
                cleared = true;
                return false;
            }
            if !stuck.open {
                toasts.push(Toast::warn(format!(
                    "{} {} is open and its exit did not go through. Close the position by hand until it is flat.",
                    stuck.strategy, stuck.pair
                )));
            }
            stuck.open = true;
            true
        });
        if cleared {
            link.save_live_stuck();
        }
        toasts
    }

    /// Reads the account and the price for one pending candle, then decides it.
    fn judge(
        &mut self,
        link: &StrategyLink,
        event: &LiveCandleEvent,
        now: UnixMs,
        tickers: &[TickerInfo],
    ) -> Judgement {
        let approval = link.approval_for(&session_row(&event.session)).cloned();
        let ticker = tickers
            .iter()
            .copied()
            .find(|ticker| pair_matches_ticker(&event.session.pair, ticker));
        let Some(ticker) = ticker else {
            // Without a chart there is no price: each signal waits until it is too old.
            let mut seen: Vec<(SignalSide, SignalKind)> = Vec::new();
            let mut decisions = Vec::new();
            for signal in &event.candle.signals {
                if seen.contains(&(signal.side, signal.kind)) {
                    continue;
                }
                seen.push((signal.side, signal.kind));
                decisions.push(Decision::Refuse {
                    key: signal_key(&event.session, &event.candle, signal),
                    side: signal.side,
                    kind: signal.kind,
                    reason: RefusalReason::PriceUnknown,
                });
            }
            return Judgement {
                ticker: None,
                price: None,
                owned_side: None,
                decisions,
            };
        };
        let price = self.fresh_mark(ticker, now);
        let Some(engine) = self.paper.engine() else {
            return Judgement {
                ticker: Some(ticker),
                price,
                owned_side: None,
                decisions: Vec::new(),
            };
        };
        let instrument = ticker.instrument_id();
        let position =
            engine.position_key_owner(instrument, |key| key_belongs_to(key, &event.session));
        let position_side = open_side(engine, instrument);
        let owned_side = matches!(position, PositionOwner::Keyed { .. })
            .then_some(position_side)
            .flatten();
        // A close sent in parts is not used up by its first key: the next part has a new one.
        let key_used =
            |key: &str| engine.client_order_id(key).is_some() && !link.closes.contains_key(key);
        let context = AccountContext {
            price,
            position,
            position_side,
            has_working_orders: engine
                .live_working_orders()
                .iter()
                .any(|order| order.instrument == instrument),
            daily_loss_limit_set: engine.config().risk.max_daily_loss_cents.is_some(),
            max_order_size_set: engine.config().max_order_notional_cents.is_some(),
            live_account: self.paper.is_live_account(),
            key_used: &key_used,
        };
        let mut decisions = decide(
            &event.candle,
            &event.session,
            approval.as_ref(),
            &context,
            now.as_u64(),
        );
        // An exit with no open position on its side is decided here, so that
        // every signal gets its one final line.
        let mut missing: Vec<Decision> = Vec::new();
        for signal in event
            .candle
            .signals
            .iter()
            .filter(|s| s.kind == SignalKind::Exit)
        {
            let key = signal_key(&event.session, &event.candle, signal);
            let known = decisions.iter().any(|d| decision_key(d) == key);
            if !known && position_side != Some(signal.side) {
                missing.push(Decision::Refuse {
                    key,
                    side: signal.side,
                    kind: signal.kind,
                    reason: RefusalReason::NothingToClose,
                });
            }
        }
        decisions.splice(0..0, missing);
        // A close already sent in parts goes on to its end, whatever its age: close_own writes its final line.
        for decision in &mut decisions {
            let resumed = match decision {
                Decision::Refuse {
                    key,
                    kind: SignalKind::Exit,
                    reason: RefusalReason::TooOld,
                    ..
                } if link.closes.contains_key(key.as_str()) => Some(key.clone()),
                _ => None,
            };
            if let Some(key) = resumed {
                *decision = Decision::CloseOwn { key };
            }
        }
        Judgement {
            ticker: Some(ticker),
            price,
            owned_side,
            decisions,
        }
    }

    /// Instruments of the open panes matching the active feed source, which
    /// decide what the signals can trade.
    fn pane_tickers(&self) -> Vec<TickerInfo> {
        let source = self.paper_price_source();
        self.iter_all_pane_states()
            .filter(|state| {
                let feed = state.feed_source();
                match source {
                    super::orders::PriceSource::Live => feed.is_live_mode(),
                    super::orders::PriceSource::Replay => feed.is_replay(),
                    super::orders::PriceSource::Demo => feed.is_demo(),
                }
            })
            .filter_map(|state| state.stream_pair())
            .collect()
    }

    /// Acts on one decision and returns its outcome text. `run` is the close
    /// already sent in parts for an exit, if any.
    fn carry_out(
        &mut self,
        decision: &Decision,
        judgement: &Judgement,
        event: &LiveCandleEvent,
        now: UnixMs,
        run: Option<CloseRun>,
    ) -> Carried {
        match decision {
            Decision::PlaceEntry {
                key,
                side,
                notional_cents,
                stop_ratio,
            } => Carried::done(match (judgement.ticker, judgement.price) {
                (Some(ticker), Some(price)) => self.place_entry(
                    key,
                    *side,
                    *notional_cents,
                    *stop_ratio,
                    ticker,
                    price,
                    event,
                    now,
                ),
                _ => "not placed: no live price".to_owned(),
            }),
            Decision::CloseOwn { key } => match (judgement.ticker, judgement.price) {
                (Some(ticker), Some(_)) => {
                    let deadline =
                        event.candle.close_time + event.session.timeframe.to_milliseconds();
                    self.close_own(key, run, ticker, &event.session.strategy, now, deadline)
                }
                _ => Carried::done("exit not done: no live price".to_owned()),
            },
            Decision::ShowOnly { .. } => Carried::done("shown only: no entry is placed".to_owned()),
            Decision::Refuse { reason, kind, .. } => {
                let text = refusal_text(*reason, judgement.ticker.as_ref(), &event.session.pair);
                Carried::done(match kind {
                    SignalKind::Entry => format!("not placed: {text}"),
                    SignalKind::Exit => format!("exit not done: {text}"),
                })
            }
        }
    }

    fn strategy_as_of(&self, now: UnixMs) -> UnixMs {
        self.paper
            .engine()
            .map_or(now, |engine| engine.clock())
            .max(now)
    }

    #[allow(clippy::too_many_arguments)]
    fn place_entry(
        &mut self,
        key: &str,
        side: SignalSide,
        notional_cents: i64,
        stop_ratio: f64,
        ticker: TickerInfo,
        price: f64,
        event: &LiveCandleEvent,
        now: UnixMs,
    ) -> String {
        let (order_side, label) = match side {
            SignalSide::Long => (PaperOrderSide::Buy, "buy"),
            SignalSide::Short => (PaperOrderSide::Sell, "sell"),
        };
        // The size is chosen on the price the engine checks the order cap with.
        let sizing_price = self
            .paper
            .engine()
            .and_then(|engine| engine.market_entry_price(ticker.instrument_id(), order_side))
            .map_or(price, |checked| checked.to_f64());
        let contract_size = ticker.contract_size.map_or(1.0, |size| size.as_f64());
        let qty = order_qty(notional_cents, sizing_price, contract_size, &ticker);
        if qty.units <= 0 {
            return format!(
                "not placed: ${:.2} does not buy one lot at {sizing_price}",
                notional_cents as f64 / 100.0
            );
        }
        let stop_price = match side {
            SignalSide::Long => price * (1.0 - stop_ratio),
            SignalSide::Short => price * (1.0 + stop_ratio),
        };
        let stop = Price::from_f64(stop_price).round_to_min_tick(ticker.min_ticksize);
        let request = PaperOrderRequest::market(ticker.instrument_id(), order_side, qty)
            .with_client_tag(event.session.strategy.clone());
        let as_of = self.strategy_as_of(now);
        let result = self.paper.engine_mut().and_then(|engine| {
            engine
                .submit_bracket_idempotent(key.to_owned(), request, Some(stop), None, as_of)
                .map(|submitted| submitted.order_id)
                .map_err(|error| error.to_string())
        });
        match self.strategy_record(ticker.instrument_id(), result) {
            Recorded::Placed => format!(
                "placed {label} {} with a stop at {}",
                qty.to_f64(),
                stop.to_f64()
            ),
            Recorded::Refused(reason) => format!("not placed: {reason}"),
        }
    }

    /// Closes the position this strategy opened with a market order. A thin book
    /// fills only part of it: the rest goes out again on the next tick under a new
    /// key, but only while the book offers size and the exit is not too old. The
    /// protective stop stays until the position is flat.
    fn close_own(
        &mut self,
        key: &str,
        run: Option<CloseRun>,
        ticker: TickerInfo,
        strategy: &str,
        now: UnixMs,
        deadline: u64,
    ) -> Carried {
        let instrument = ticker.instrument_id();
        let units = self.open_units(instrument);
        if units == 0 {
            return Carried::done("closed the position it opened and removed its stop".to_owned());
        }
        let start = run.map_or(units, |run| run.start_units);
        let sent = run.map_or(0, |run| run.sent);
        if now.as_u64() > deadline {
            return Carried::done(match sent {
                0 => "exit not done: the candle is too old to act on".to_owned(),
                _ => partial_text(start, units),
            });
        }
        let next = CloseRun {
            sent,
            start_units: start,
        };
        let closing = self
            .paper
            .engine()
            .and_then(|engine| open_side(engine, instrument));
        let has_size =
            closing.is_some_and(|side| self.book_offers_size(instrument, close_order_side(side)));
        if !has_size {
            let text = match sent {
                0 => "waiting: the order book has no size to close against".to_owned(),
                _ => partial_text(start, units),
            };
            return Carried::waiting(text, next);
        }

        let as_of = self.strategy_as_of(now);
        let attempt = close_attempt_key(key, sent);
        let result = self.paper.engine_mut().and_then(|engine| {
            engine
                .close_position_idempotent(attempt, instrument, as_of, Some(strategy.to_owned()))
                .map(|submitted| submitted.order_id)
                .map_err(|error| error.to_string())
        });
        let recorded = self.strategy_record(instrument, result);
        self.cancel_protective_stops(instrument, as_of);
        let sent_now = CloseRun {
            sent: sent + 1,
            start_units: start,
        };
        match recorded {
            Recorded::Refused(reason) => {
                Carried::waiting(format!("exit not done: {reason}"), sent_now)
            }
            Recorded::Placed => {
                let left = self.open_units(instrument);
                if left == 0 {
                    Carried::done("closed the position it opened and removed its stop".to_owned())
                } else {
                    Carried::waiting(partial_text(start, left), sent_now)
                }
            }
        }
    }

    /// Whether the book offers size on `side`, which a market close fills against.
    fn book_offers_size(&self, instrument: InstrumentId, side: PaperOrderSide) -> bool {
        let Some(engine) = self.paper.engine() else {
            return false;
        };
        let Some(quote) = engine.market_marks().get(&instrument) else {
            return false;
        };
        let (price, size) = match side {
            PaperOrderSide::Sell => (quote.bid, quote.available_bid_qty),
            PaperOrderSide::Buy => (quote.ask, quote.available_ask_qty),
        };
        let cap = [size, engine.config().max_fill_qty_per_quote]
            .into_iter()
            .flatten()
            .map(|qty| qty.units)
            .min();
        price.is_some() && cap.is_none_or(|units| units > 0)
    }

    /// Units of the open position in `instrument`, without its side.
    fn open_units(&self, instrument: InstrumentId) -> i64 {
        self.paper.engine().map_or(0, |engine| {
            engine
                .live_positions()
                .iter()
                .filter(|p| p.instrument == instrument)
                .map(|p| p.signed_qty_units.abs())
                .sum()
        })
    }

    /// Cancels the stop children left on an instrument this strategy closed.
    fn cancel_protective_stops(&mut self, instrument: exchange::InstrumentId, as_of: UnixMs) {
        let Some(engine) = self.paper.engine() else {
            return;
        };
        if engine
            .live_positions()
            .iter()
            .any(|p| p.instrument == instrument && p.signed_qty_units != 0)
        {
            return;
        }
        let stops: Vec<u64> = engine
            .live_working_orders()
            .iter()
            .filter(|order| order.instrument == instrument && order.oco_group.is_some())
            .map(|order| order.order_id)
            .collect();
        for order_id in stops {
            if let Err(error) = self.paper.cancel_order(order_id, as_of) {
                log::warn!("Protective stop #{order_id} not cancelled: {error}");
            }
        }
    }

    /// Shared tail of the strategy submits: the same bookkeeping as a ticket,
    /// and the engine's refusal or rejection reason.
    fn strategy_record(
        &mut self,
        instrument: exchange::InstrumentId,
        result: Result<u64, String>,
    ) -> Recorded {
        let scanner = self.paper_scanner_snapshot(instrument);
        match self.paper.record_submit(result, scanner.as_ref(), None) {
            Err(err) => Recorded::Refused(err),
            Ok(order_id) => match self.paper.rejection_reason(order_id) {
                Some(reason) => Recorded::Refused(format!(
                    "rejected by the paper engine (order #{order_id}): {reason}"
                )),
                None => Recorded::Placed,
            },
        }
    }

    // --- Views ---

    /// The "Strategy signals" section of the paper orders drawer.
    pub(super) fn strategy_link_view(&self) -> Element<'_, DashboardMessage> {
        let link = &self.paper_accounts.strategies;
        let now = UnixMs::now();
        let wrap = |message: Message| DashboardMessage::StrategyLink(message);
        let mut section =
            column![text("Strategy signals").size(style::text_size::SMALL)].spacing(4);
        for stuck in link.stuck_now().values().filter(|stuck| stuck.open) {
            section = section.push(
                text(format!(
                    "Warning: {} {} is open and its exit did not go through ({}). Close the position by hand until it is flat.",
                    stuck.strategy, stuck.pair, stuck.reason
                ))
                .size(style::text_size::SMALL),
            );
        }

        let account = if self.is_demo_active() {
            "Orders go to the DEMO practice account only."
        } else {
            "Orders go to the paper account with live prices."
        };
        section = section.push(text(account).size(style::text_size::SMALL));
        if let Some(reason) = blocked_reason(
            self.paper.is_initialized(),
            self.replay_session().is_active(),
        ) {
            section = section.push(text(reason).size(style::text_size::SMALL));
        }
        if let Some(problem) = &link.settings_problem {
            section = section.push(
                text(format!(
                    "The strategy settings file could not be read, so nothing is approved: {problem}"
                ))
                .size(style::text_size::SMALL),
            );
        }
        if let Some(notice) = &link.notice {
            section = section.push(text(notice.clone()).size(style::text_size::SMALL));
        }
        if let Some(problem) = &link.save_problem {
            section = section.push(text(problem.clone()).size(style::text_size::SMALL));
        }
        section = section.push(self.limits_notice());

        let folder = row![
            text_input(
                "Folder with the worker's .live.jsonl files",
                &link.folder_input
            )
            .on_input(move |value| wrap(Message::FolderChanged(value)))
            .on_submit(wrap(Message::ApplyFolder))
            .size(style::text_size::SMALL)
            .width(Length::Fill),
            button(text("Apply").size(style::text_size::SMALL))
                .on_press(wrap(Message::ApplyFolder)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        section = section.push(folder);

        if link.settings.folder.is_none() {
            section = section.push(
                text("Enter the folder the worker writes to, then press Apply.")
                    .size(style::text_size::SMALL),
            );
        } else if link.files.is_empty() {
            section = section
                .push(text("No strategy files in this folder yet.").size(style::text_size::SMALL));
        }
        for status in &link.files {
            section = section.push(self.strategy_row(status, now));
        }

        if !link.outcomes.is_empty() {
            section =
                section.push(text("Last outcomes (newest first)").size(style::text_size::SMALL));
            for outcome in &link.outcomes {
                section = section.push(text(outcome.line.clone()).size(style::text_size::TINY));
            }
        }
        section.into()
    }

    fn limits_notice(&self) -> Element<'_, DashboardMessage> {
        let Some(engine) = self.paper.engine() else {
            return column![].into();
        };
        let mut lines = column![].spacing(2);
        if engine.config().risk.max_daily_loss_cents.is_none() {
            lines = lines.push(
                text("Set a daily loss limit first: Risk limits, then Daily loss limit $.")
                    .size(style::text_size::SMALL),
            );
        }
        if engine.config().max_order_notional_cents.is_none() {
            lines = lines.push(
                text("Set a maximum order size first: Risk limits, then Max order $.")
                    .size(style::text_size::SMALL),
            );
        }
        lines.into()
    }

    fn strategy_row(&self, status: &LiveFileStatus, now: UnixMs) -> Element<'_, DashboardMessage> {
        let link = &self.paper_accounts.strategies;
        let wrap = |message: Message| DashboardMessage::StrategyLink(message);
        let Some(row) = status_row(status) else {
            let problem = status
                .problem
                .clone()
                .unwrap_or_else(|| "The worker has not written its settings yet.".to_owned());
            return text(format!("A strategy file is not readable yet: {problem}"))
                .size(style::text_size::SMALL)
                .into();
        };
        let session = link.sessions.get(&row);
        let mut lines = column![
            text(format!(
                "{} · {} · {}",
                status.strategy.as_deref().unwrap_or("?"),
                status.pair.as_deref().unwrap_or("?"),
                status.timeframe.map_or("?".to_owned(), |tf| tf.to_string()),
            ))
            .size(style::text_size::SMALL),
            text(format!(
                "Look-ahead test: {}",
                status.lookahead.map_or("not run yet", lookahead_text)
            ))
            .size(style::text_size::SMALL),
            text(match status.last_candle_time {
                Some(t) => format!("Last candle checked: {}", utc(UnixMs::new(t))),
                None => "No candle checked yet".to_owned(),
            })
            .size(style::text_size::SMALL),
        ]
        .spacing(2);
        if worker_is_late(status, now.as_u64()) {
            lines = lines.push(text("Worker has stopped reporting").size(style::text_size::SMALL));
        }
        if let Some(problem) = &status.problem {
            lines = lines
                .push(text(format!("Last file problem: {problem}")).size(style::text_size::TINY));
        }
        if let Some(applied) = session.and_then(applied_text) {
            lines = lines.push(text(applied).size(style::text_size::TINY));
        }
        if let Some(not_applied) = session.and_then(not_applied_text) {
            lines = lines.push(text(not_applied).size(style::text_size::TINY));
        }
        let blocked = status.entry_block;
        if let Some(reason) = blocked {
            let pair = status.pair.as_deref().unwrap_or_default();
            lines = lines.push(
                text(format!(
                    "Approval is not offered: {}.",
                    refusal_text(reason, None, pair)
                ))
                .size(style::text_size::SMALL),
            );
        }

        let approval = link.approval_for(&row);
        let approval_line = match approval {
            None => "Not approved. Approve it to place entries.".to_owned(),
            Some(approval) => {
                let mode = match approval.mode {
                    ApprovalMode::ShowOnly => "Show only: signals are shown and no entry is placed",
                    ApprovalMode::Paper => {
                        "Paper: entries and exits are placed on the paper account"
                    }
                };
                format!(
                    "{mode}. ${:.2} per entry, approved {}",
                    approval.notional_cents as f64 / 100.0,
                    utc(UnixMs::new(approval.approved_at))
                )
            }
        };
        lines = lines.push(text(approval_line).size(style::text_size::SMALL));
        let code_changed = approval
            .is_some_and(|approval| status.version.as_deref() != Some(approval.version.as_str()));
        if code_changed {
            lines = lines.push(
                text(
                    "Code changed since you approved it: approve again before entries are placed.",
                )
                .size(style::text_size::SMALL),
            );
        }
        // Entries are off here, but an open position still closes on its exit.
        let entries_off = approval.is_none_or(|approval| approval.mode == ApprovalMode::ShowOnly)
            || code_changed
            || status.lookahead != Some(LookaheadStatus::Clean);
        if entries_off {
            lines = lines.push(text(EXIT_NOTE).size(style::text_size::SMALL));
        }

        let size_text = link.sizes.get(&row).cloned().unwrap_or_else(|| {
            approval
                .map(|a| format!("{:.2}", a.notional_cents as f64 / 100.0))
                .unwrap_or_default()
        });
        let size_row = row.clone();
        let size_for_input = row.clone();
        let approve_row = (blocked.is_none()).then(|| row.clone());
        let controls = row![
            text_input("USD per entry", &size_text)
                .on_input(move |value| wrap(Message::SizeChanged(size_for_input.clone(), value)))
                .size(style::text_size::SMALL)
                .width(Length::Fixed(120.0)),
            button(text("Show only").size(style::text_size::SMALL))
                .on_press_maybe(approve_row.clone().map(|row| wrap(Message::ShowOnly(row)))),
            button(text("Paper").size(style::text_size::SMALL))
                .on_press_maybe(approve_row.map(|row| wrap(Message::Paper(row)))),
            button(text("Remove").size(style::text_size::SMALL))
                .on_press(wrap(Message::Remove(size_row))),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        lines.push(controls).spacing(4).into()
    }
}

/// Whether a decision is about an exit.
/// A quantity in plain units, such as "0.4" or "1.0".
fn qty_text(units: i64) -> String {
    format!("{:?}", Qty::from_units(units).to_f64())
}

/// The strategy's exits that the live link applies to its positions, in short.
fn applied_text(session: &LiveSession) -> Option<String> {
    let rules = session.exit_rules.as_ref()?;
    let mut parts = vec![format!("stop {:.0}%", rules.stoploss * 100.0)];
    if !rules.roi.is_empty() {
        parts.push("ROI levels".to_owned());
    }
    if rules.trailing_stop {
        parts.push("trailing stop".to_owned());
    }
    Some(format!("Exits: {}", parts.join(", ")))
}

/// Exits the worker sends that the paper engine does not apply.
fn not_applied_text(session: &LiveSession) -> Option<String> {
    let mut parts = Vec::new();
    if session.exit_rules.is_none() {
        if !session.minimal_roi.is_empty() {
            parts.push("ROI take-profit levels");
        }
        if session.trailing_stop {
            parts.push("trailing stop");
        }
    }
    if session
        .not_modelled
        .iter()
        .any(|item| item.contains("callback") || item.contains("custom_exit"))
    {
        parts.push("custom exit callbacks");
    }
    (!parts.is_empty()).then(|| {
        format!(
            "Not applied on paper (the strategy's own exits only): {}",
            parts.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::super::orders::{PaperSession, TicketOrderKind};
    use super::*;
    use data::live_signals::LiveSignalFile;
    use data::paper::{PaperConfig, PaperMarketQuote, PaperOrderSide, RiskLimits, RiskLockReason};
    use exchange::{Ticker, adapter::Exchange, unit::Price as P};

    const T0: u64 = 1_704_067_200_000;
    const H1: u64 = 3_600_000;
    const PAIR: &str = "BTC/USDT:USDT";
    const VERSION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OTHER_VERSION: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const FILE: &str = "EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl";

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "flowsurface-link-{name}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn file(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }

        fn worker_file(&self) -> std::path::PathBuf {
            self.file(FILE)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn session_line(version: &str, lookahead: &str) -> String {
        format!(
            r#"{{"type":"session","schema":"flowsurface-live-v1","strategy":"EmaTrendFollowing","version":"{version}","pair":"{PAIR}","timeframe":"1h","stoploss":-0.06,"can_short":false,"lookahead":{{"status":"{lookahead}"}},"minimal_roi":{{}},"trailing_stop":false,"not_modelled":["custom_exit"],"source":"binance-usdm","started_at":{T0}}}"#
        )
    }

    fn candle_line(t: u64, close: f64, signals: &str) -> String {
        format!(
            r#"{{"type":"candle","t":{t},"close_time":{},"evaluated_at":{},"close":{close},"signals":[{signals}]}}"#,
            t + H1,
            t + H1 + 1_000,
        )
    }

    const LONG_ENTRY: &str = r#"{"side":"long","kind":"entry","tag":"ema_cross"}"#;
    const LONG_EXIT: &str = r#"{"side":"long","kind":"exit","tag":"ema_exit"}"#;

    /// Writes a worker file with one session line and the given candle lines.
    fn write_worker(path: &std::path::Path, lines: &[String]) {
        let mut text = String::new();
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        std::fs::write(path, text).expect("write worker file");
    }

    fn append_candle(path: &std::path::Path, line: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open worker file");
        writeln!(file, "{line}").expect("append");
    }

    fn approval(mode: ApprovalMode, approved_at: u64) -> StrategyApproval {
        StrategyApproval {
            strategy: "EmaTrendFollowing".to_owned(),
            pair: PAIR.to_owned(),
            timeframe: "1h".to_owned(),
            version: VERSION.to_owned(),
            mode,
            notional_cents: 10_000,
            approved_at,
        }
    }

    /// A link that reads `dir` only through `deliver`, with the approval set.
    fn link_with(dir: &TempDir, approval: StrategyApproval) -> StrategyLink {
        let mut link = StrategyLink::open(dir.file("settings.json"));
        link.settings.approvals.push(approval);
        link
    }

    fn limited_config() -> PaperConfig {
        PaperConfig::new(10_000_000, 5)
            .expect("config")
            .with_max_order_notional_cents(Some(1_000_000))
            .expect("order limit")
            .with_risk_limits(RiskLimits {
                max_daily_loss_cents: Some(100_000),
                ..RiskLimits::default()
            })
            .expect("loss limit")
    }

    fn dash_with(config: PaperConfig) -> Dashboard {
        let mut dash = Dashboard::blank();
        dash.init_paper_session(config, UnixMs::new(T0))
            .expect("init paper");
        dash
    }

    fn quote(dash: &mut Dashboard, price: f64, at: u64) {
        let quote = PaperMarketQuote::mid_or_mark(
            btc().instrument_id(),
            UnixMs::new(at),
            P::from_f64(price),
            P::from_f64(price),
        );
        dash.paper
            .on_market_quote(quote, None, None)
            .expect("quote");
    }

    /// Reads what the worker wrote since the last read of this inbox.
    fn deliver(link: &mut StrategyLink, inbox: &mut LiveSignalInbox, now: u64) {
        let update = inbox.poll(now).expect("poll");
        link.absorb(update, true, UnixMs::new(now));
    }

    /// One tick of the active layout with the link of the app session.
    fn tick(dash: &mut Dashboard, link: StrategyLink, now: u64) -> StrategyLink {
        dash.paper_accounts.strategies = link;
        let _ = dash.strategy_link_tick_with(UnixMs::new(now), &[btc()]);
        std::mem::take(&mut dash.paper_accounts.strategies)
    }

    fn outcomes(link: &StrategyLink) -> Vec<String> {
        link.outcomes.iter().map(|o| o.line.clone()).collect()
    }

    fn ledger_len(dash: &Dashboard) -> usize {
        dash.paper.engine().expect("engine").ledger().entries.len()
    }

    fn position_qty(dash: &Dashboard) -> i64 {
        dash.paper
            .engine()
            .expect("engine")
            .live_positions()
            .iter()
            .map(|p| p.signed_qty_units)
            .sum()
    }

    fn stop_count(dash: &Dashboard) -> usize {
        dash.paper
            .engine()
            .expect("engine")
            .live_working_orders()
            .iter()
            .filter(|order| order.oco_group.is_some())
            .count()
    }

    /// The candle of `T0` closes an hour in; the strategy checks it a little later.
    const ENTRY_NOW: u64 = T0 + H1 + 30_000;

    #[test]
    fn entry_is_placed_once_with_a_stop() {
        let dir = TempDir::new("entry");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);

        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        let engine = dash.paper.engine().expect("engine");
        assert!(
            engine
                .client_order_id(&format!(
                    "sig1|EmaTrendFollowing|{}|{PAIR}|1h|{T0}|long|entry",
                    &VERSION[..12]
                ))
                .is_some()
        );
        assert_eq!(position_qty(&dash), 100_000_000);
        assert_eq!(stop_count(&dash), 1);
        let stop = dash
            .paper
            .engine()
            .expect("engine")
            .live_working_orders()
            .iter()
            .find(|order| order.oco_group.is_some())
            .and_then(|order| order.trigger_or_limit_price)
            .expect("stop price");
        assert_eq!(stop, P::from_f64(94.0));
        assert_eq!(outcomes(&link).len(), 1);
        assert!(outcomes(&link)[0].contains("placed"));
    }

    #[test]
    fn same_file_after_a_saved_and_reloaded_journal_places_nothing() {
        let dir = TempDir::new("reload");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        link.settings_path = Some(dir.file("settings.json"));
        let mut dash = dash_with(limited_config());
        dash.use_live_account_for_tests();
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        let placed_ledger = ledger_len(&dash);
        assert_eq!(position_qty(&dash), 100_000_000);

        let journal = dir.file("journal.json");
        dash.paper.save_journal_to_path(&journal).expect("save");
        link.settings
            .save(&dir.file("settings.json"))
            .expect("save settings");

        let mut reloaded = dash_with(limited_config());
        reloaded.paper = PaperSession::load_journal_from_path(&journal).expect("load");
        reloaded.use_live_account_for_tests();
        let mut restarted = StrategyLink::open(dir.file("settings.json"));
        let mut inbox = LiveSignalInbox::new(&dir.0);
        deliver(&mut restarted, &mut inbox, ENTRY_NOW);
        let restarted = tick(&mut reloaded, restarted, ENTRY_NOW + 1_000);
        assert_eq!(ledger_len(&reloaded), placed_ledger);
        assert!(outcomes(&restarted).is_empty());
    }

    #[test]
    fn restart_with_an_unprocessed_fresh_candle_places_one() {
        let dir = TempDir::new("restart");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let _ = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(position_qty(&dash), 100_000_000);

        // A new app session: no journal, no decided keys, same worker file.
        let mut fresh = dash_with(limited_config());
        quote(&mut fresh, 100.0, ENTRY_NOW);
        let mut link = StrategyLink::open(dir.file("unused-settings.json"));
        link.settings
            .approvals
            .push(approval(ApprovalMode::Paper, T0 - 1));
        let mut inbox = LiveSignalInbox::new(&dir.0);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let _ = tick(&mut fresh, link, ENTRY_NOW);
        assert_eq!(position_qty(&fresh), 100_000_000);
        assert_eq!(stop_count(&fresh), 1);
    }

    #[test]
    fn late_signal_is_refused_with_one_line() {
        let dir = TempDir::new("late");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        let late = T0 + H1 + 10 * 60_000;
        quote(&mut dash, 100.0, late);
        deliver(&mut link, &mut inbox, late);
        let link = tick(&mut dash, link, late);
        let link = tick(&mut dash, link, late + 1_000);
        assert_eq!(position_qty(&dash), 0);
        assert_eq!(outcomes(&link).len(), 1);
        assert!(outcomes(&link)[0].contains("too old"));
    }

    #[test]
    fn code_change_is_refused() {
        let dir = TempDir::new("code");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut changed = approval(ApprovalMode::Paper, T0 - 1);
        changed.version = OTHER_VERSION.to_owned();
        let mut link = link_with(&dir, changed);
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(position_qty(&dash), 0);
        assert!(outcomes(&link)[0].contains("changed since you approved"));
    }

    #[test]
    fn missing_limits_are_refused() {
        let dir = TempDir::new("limits");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(PaperConfig::new(10_000_000, 5).expect("config"));
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(position_qty(&dash), 0);
        assert!(outcomes(&link)[0].contains("daily loss limit"));
    }

    #[test]
    fn manual_position_on_the_instrument_is_left_alone() {
        let dir = TempDir::new("manual");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("1".to_owned());
        dash.submit_paper_ticket().expect("manual buy");
        let before = ledger_len(&dash);

        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(ledger_len(&dash), before);
        assert!(outcomes(&link)[0].contains("already open"));
    }

    #[test]
    fn manual_trade_after_entry_makes_exit_leave_it_alone() {
        let dir = TempDir::new("mixed");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let mut link = tick(&mut dash, link, ENTRY_NOW);

        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Sell);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("0.5".to_owned());
        dash.submit_paper_ticket().expect("manual sell");

        let exit_at = T0 + 2 * H1;
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        quote(&mut dash, 100.0, exit_at + 30_000);
        deliver(&mut link, &mut inbox, exit_at + 30_000);
        let link = tick(&mut dash, link, exit_at + 30_000);
        assert_eq!(position_qty(&dash), 50_000_000);
        assert!(outcomes(&link)[0].contains("leaves it alone"));
    }

    #[test]
    fn exit_closes_the_position_and_removes_its_stop() {
        let dir = TempDir::new("exit");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let mut link = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(stop_count(&dash), 1);

        let exit_now = T0 + 2 * H1 + 30_000;
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        quote(&mut dash, 100.0, exit_now);
        deliver(&mut link, &mut inbox, exit_now);
        let link = tick(&mut dash, link, exit_now);
        assert_eq!(position_qty(&dash), 0);
        assert_eq!(stop_count(&dash), 0);
        assert!(outcomes(&link)[0].contains("closed the position"));
    }

    #[test]
    fn replay_and_no_session_pause_the_link() {
        assert_eq!(blocked_reason(true, true), Some("Paused during replay"));
        assert!(blocked_reason(false, false).is_some());
        assert_eq!(blocked_reason(true, false), None);
    }

    #[test]
    fn kill_switch_blocks_entries() {
        let dir = TempDir::new("kill");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        dash.paper_desk_update(super::super::paper_desk::Message::KillSwitch);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(position_qty(&dash), 0);
        assert_eq!(outcomes(&link).len(), 1);
    }

    #[test]
    fn daily_loss_lock_blocks_entries() {
        let dir = TempDir::new("loss");
        let config = PaperConfig::new(10_000_000, 5)
            .expect("config")
            .with_max_order_notional_cents(Some(1_000_000))
            .expect("order limit")
            .with_risk_limits(RiskLimits {
                max_daily_loss_cents: Some(1_000),
                ..RiskLimits::default()
            })
            .expect("loss limit");
        let mut dash = dash_with(config);
        quote(&mut dash, 100.0, T0 + 1_000);
        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("1".to_owned());
        dash.submit_paper_ticket().expect("manual buy");
        quote(&mut dash, 50.0, T0 + 2_000);
        // Flatten the manual position, so the only thing that can refuse is the lock.
        dash.paper
            .engine_mut()
            .expect("engine")
            .close_position(btc().instrument_id(), UnixMs::new(T0 + 2_500), None)
            .expect("close");
        let locks = dash.paper.engine().expect("engine").risk_status().locks;
        assert!(locks.iter().any(|l| l.reason == RiskLockReason::DailyLoss));

        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 50.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let now = T0 + H1 + 30_000;
        quote(&mut dash, 50.0, now);
        deliver(&mut link, &mut inbox, now);
        let link = tick(&mut dash, link, now);
        assert_eq!(position_qty(&dash), 0);
        assert!(
            outcomes(&link)[0].contains("rejected"),
            "{:?}",
            outcomes(&link)
        );
    }

    #[test]
    fn two_layouts_do_not_double_process() {
        let dir = TempDir::new("layouts");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut layout_a = dash_with(limited_config());
        quote(&mut layout_a, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        layout_a.paper_accounts.strategies = link;

        // Layout B takes the account; layout A keeps no session and no link.
        let mut layout_b = Dashboard::blank();
        let moved = layout_a.take_paper_session();
        layout_b.adopt_paper_session(moved);
        assert!(!layout_a.paper.is_initialized());

        layout_a.strategy_link_tick_with(UnixMs::new(ENTRY_NOW), &[btc()]);
        layout_a.strategy_link_tick_with(UnixMs::new(ENTRY_NOW + 1_000), &[btc()]);
        layout_b.strategy_link_tick_with(UnixMs::new(ENTRY_NOW), &[btc()]);
        layout_b.strategy_link_tick_with(UnixMs::new(ENTRY_NOW + 1_000), &[btc()]);
        assert_eq!(position_qty(&layout_b), 100_000_000);
        assert_eq!(stop_count(&layout_b), 1);
        assert!(!layout_a.paper.is_initialized());
    }

    #[test]
    fn unreadable_settings_approve_nothing_and_are_not_overwritten() {
        let dir = TempDir::new("settings");
        let path = dir.file("settings.json");
        std::fs::write(&path, "{ not json").expect("write");
        let link = StrategyLink::open(path.clone());
        assert!(link.settings.approvals.is_empty());
        assert!(link.settings_problem.is_some());

        let mut link = link;
        link.files = Vec::new();
        link.update(
            Message::SizeChanged("row".to_owned(), "100".to_owned()),
            UnixMs::new(T0),
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "{ not json");
    }

    #[test]
    fn paper_approval_stores_version_and_time_and_refuses_biased_lookahead() {
        let dir = TempDir::new("approve");
        let row = row_id("EmaTrendFollowing", PAIR, "1h");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "biased"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = StrategyLink::open(dir.file("settings.json"));
        link.settings.folder = None;
        let update = inbox.poll(ENTRY_NOW).expect("poll");
        link.absorb(update, true, UnixMs::new(ENTRY_NOW));
        link.update(
            Message::SizeChanged(row.clone(), "100".to_owned()),
            UnixMs::new(ENTRY_NOW),
        );
        link.update(Message::Paper(row.clone()), UnixMs::new(ENTRY_NOW));
        assert!(link.settings.approvals.is_empty());
        assert!(link.notice.as_deref().unwrap_or("").contains("look-ahead"));

        std::fs::write(
            dir.worker_file(),
            format!(
                "{}\n{}\n",
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY)
            ),
        )
        .expect("rewrite");
        let mut inbox = LiveSignalInbox::new(&dir.0);
        link.absorb(
            inbox.poll(ENTRY_NOW).expect("poll"),
            true,
            UnixMs::new(ENTRY_NOW),
        );
        link.update(Message::Paper(row.clone()), UnixMs::new(ENTRY_NOW));
        let approval = link.settings.approvals.first().expect("approved");
        assert_eq!(approval.version, VERSION);
        assert_eq!(approval.approved_at, ENTRY_NOW);
        assert_eq!(approval.mode, ApprovalMode::Paper);

        link.update(Message::Remove(row), UnixMs::new(ENTRY_NOW));
        assert!(link.settings.approvals.is_empty());
    }

    #[test]
    fn journal_names_the_strategy_of_its_trades() {
        let dir = TempDir::new("journal");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let _ = tick(&mut dash, link, ENTRY_NOW);
        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Sell);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("1".to_owned());
        dash.submit_paper_ticket().expect("manual close");

        let engine = dash.paper.engine().expect("engine");
        let episodes = data::live_signals::episodes_with_strategy(engine);
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].strategy.as_deref(), Some("EmaTrendFollowing"));
        let csv = data::journal::export_episodes_csv(&episodes);
        assert!(
            csv.lines()
                .nth(1)
                .expect("row")
                .ends_with(",EmaTrendFollowing")
        );
    }

    fn cfg(max_order: i64) -> PaperConfig {
        PaperConfig::new(10_000_000, 0)
            .unwrap()
            .with_max_order_notional_cents(Some(max_order))
            .unwrap()
            .with_risk_limits(RiskLimits {
                max_daily_loss_cents: Some(100_000),
                ..RiskLimits::default()
            })
            .unwrap()
    }

    fn entered(
        name: &str,
        config: PaperConfig,
    ) -> (TempDir, Dashboard, StrategyLink, LiveSignalInbox) {
        let dir = TempDir::new(name);
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(config);
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        (dir, dash, link, inbox)
    }

    /// Appends the candle opened at `t` with `signals`, then ticks 30 s after it closed.
    fn next_candle_step(
        dir: &TempDir,
        dash: &mut Dashboard,
        mut link: StrategyLink,
        inbox: &mut LiveSignalInbox,
        t: u64,
        signals: &str,
        price: f64,
    ) -> StrategyLink {
        let now = t + H1 + 30_000;
        append_candle(&dir.worker_file(), &candle_line(t, price, signals));
        quote(dash, price, now);
        deliver(&mut link, inbox, now);
        tick(dash, link, now)
    }

    #[test]
    fn exit_is_not_blocked_by_max_order_size() {
        let (dir, mut dash, link, mut inbox) = entered("r-cap", cfg(10_100));
        assert!(position_qty(&dash) > 0, "{:?}", outcomes(&link));
        let link = next_candle_step(&dir, &mut dash, link, &mut inbox, T0 + H1, LONG_EXIT, 102.0);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
    }

    #[test]
    fn entry_at_the_max_order_size_is_placed() {
        let (_dir, dash, link, _inbox) = entered("r-atcap", cfg(10_000));
        assert!(position_qty(&dash) > 0, "{:?}", outcomes(&link));
    }

    #[test]
    fn show_only_places_no_entry_and_closes_an_own_position() {
        let (dir, mut dash, mut link, mut inbox) = entered("r-show", limited_config());
        link.settings.approvals[0].mode = ApprovalMode::ShowOnly;
        let link = next_candle_step(&dir, &mut dash, link, &mut inbox, T0 + H1, LONG_EXIT, 100.0);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
        assert!(outcomes(&link)[0].contains("closed the position"));

        let before = ledger_len(&dash);
        let link = next_candle_step(
            &dir,
            &mut dash,
            link,
            &mut inbox,
            T0 + 2 * H1,
            LONG_ENTRY,
            100.0,
        );
        assert_eq!(ledger_len(&dash), before, "{:?}", outcomes(&link));
        assert!(outcomes(&link)[0].contains("no entry is placed"));
    }

    #[test]
    fn other_timeframe_does_not_close_the_position() {
        let (dir, mut dash, mut link, mut inbox) = entered("r-tf", limited_config());
        let m15 = 900_000;
        let t = T0 + H1;
        std::fs::write(
            dir.file("EmaTrendFollowing__BTC_USDT_USDT__15m.live.jsonl"),
            format!(
                "{}\n{{\"type\":\"candle\",\"t\":{t},\"close_time\":{},\"evaluated_at\":{},\"close\":100.0,\"signals\":[{LONG_EXIT}]}}\n",
                session_line(OTHER_VERSION, "biased").replace("\"1h\"", "\"15m\""),
                t + m15,
                t + m15 + 1_000
            ),
        )
        .unwrap();
        let now = t + m15 + 30_000;
        quote(&mut dash, 100.0, now);
        deliver(&mut link, &mut inbox, now);
        let link = tick(&mut dash, link, now);
        assert!(position_qty(&dash) > 0, "{:?}", outcomes(&link));
    }

    #[test]
    fn exit_waits_for_a_candle_dated_a_little_ahead_of_a_slow_local_clock() {
        let (dir, mut dash, mut link, mut inbox) = entered("r-skew", limited_config());
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        // Local clock 7 s behind the exchange: the candle closes 7 s after it.
        let early = T0 + 2 * H1 - 7_000;
        quote(&mut dash, 100.0, early);
        deliver(&mut link, &mut inbox, early);
        let link = tick(&mut dash, link, early);
        assert!(position_qty(&dash) > 0, "{:?}", outcomes(&link));
        let later = T0 + 2 * H1 + 30_000;
        quote(&mut dash, 100.0, later);
        let link = tick(&mut dash, link, later);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
    }

    #[test]
    fn removed_approval_stays_removed_across_accounts() {
        let dir = TempDir::new("r-acct");
        let path = dir.file("settings.json");
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        link.settings_path = Some(path.clone());
        link.save();
        link.update(
            Message::Remove(row_id("EmaTrendFollowing", PAIR, "1h")),
            UnixMs::new(T0),
        );
        // Practice data on screen, then the live data back: one link, one settings file.
        link.use_account(Account::Practice);
        link.finish(
            "k".to_owned(),
            UnixMs::new(T0),
            String::new(),
            String::new(),
        );
        link.use_account(Account::Live);
        link.finish(
            "k2".to_owned(),
            UnixMs::new(T0),
            String::new(),
            String::new(),
        );
        assert!(StrategyLink::open(path).settings.approvals.is_empty());
    }

    #[test]
    fn practice_decisions_do_not_eat_live_signals() {
        let dir = TempDir::new("r-eat");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut seed = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        seed.settings_path = Some(dir.file("settings.json"));
        seed.save();
        // Replay or demo data: the practice account places the entry.
        let mut demo = dash_with(limited_config());
        quote(&mut demo, 100.0, ENTRY_NOW);
        let mut link = StrategyLink::open(dir.file("settings.json"));
        let mut inbox = LiveSignalInbox::new(&dir.0);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut demo, link, ENTRY_NOW);
        assert!(position_qty(&demo) > 0, "{:?}", outcomes(&link));
        // Back on the live account the reader starts again: the same candle is judged and placed.
        let mut live = dash_with(limited_config());
        live.use_live_account_for_tests();
        quote(&mut live, 100.0, ENTRY_NOW);
        // The switch restarts the reader; its next poll delivers the newest candle again.
        let mut link = tick(&mut live, link, ENTRY_NOW);
        let mut inbox = LiveSignalInbox::new(&dir.0);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut live, link, ENTRY_NOW);
        assert!(position_qty(&live) > 0, "{:?}", outcomes(&link));
    }

    #[test]
    fn failed_save_is_shown_until_a_save_works() {
        let dir = TempDir::new("r-save");
        std::fs::write(dir.file("blocker"), "x").unwrap();
        let mut link = StrategyLink::open(dir.file("settings.json"));
        link.settings_path = Some(dir.file("blocker").join("settings.json"));
        link.settings
            .approvals
            .push(approval(ApprovalMode::Paper, T0));
        link.update(
            Message::Remove(row_id("EmaTrendFollowing", PAIR, "1h")),
            UnixMs::new(T0),
        );
        assert!(
            link.save_problem.is_some(),
            "removal was not saved and nothing says so"
        );
        link.settings_path = Some(dir.file("settings.json"));
        link.update(
            Message::SizeChanged("row".to_owned(), "100".to_owned()),
            UnixMs::new(T0),
        );
        link.update(
            Message::Remove(row_id("EmaTrendFollowing", PAIR, "1h")),
            UnixMs::new(T0),
        );
        assert!(link.save_problem.is_none());
    }

    #[test]
    fn exit_too_late_stays_a_warning_with_one_toast_until_the_position_is_flat() {
        let (dir, mut dash, link, mut inbox) = entered("r-stuck", limited_config());
        // The exit candle closed at T0+2h; an hour and a half later it is too old.
        let late = T0 + 3 * H1 + 30_000;
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        quote(&mut dash, 100.0, late);
        let mut link = link;
        deliver(&mut link, &mut inbox, late);
        dash.paper_accounts.strategies = link;
        let toasts = dash.strategy_link_tick_with(UnixMs::new(late), &[btc()]);
        let link = std::mem::take(&mut dash.paper_accounts.strategies);
        assert_eq!(position_qty(&dash), 100_000_000);
        assert!(
            outcomes(&link)[0].contains("too old"),
            "{:?}",
            outcomes(&link)
        );
        assert_eq!(toasts.len(), 1);
        assert!(link.practice_stuck.values().any(|stuck| stuck.open));

        dash.paper_accounts.strategies = link;
        assert!(
            dash.strategy_link_tick_with(UnixMs::new(late + 1_000), &[btc()])
                .is_empty()
        );

        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Sell);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("1".to_owned());
        dash.submit_paper_ticket().expect("flatten by hand");
        let _ = dash.strategy_link_tick_with(UnixMs::new(late + 2_000), &[btc()]);
        assert!(
            std::mem::take(&mut dash.paper_accounts.strategies)
                .practice_stuck
                .is_empty()
        );
    }
    /// The book offers `available` on both sides, with the mid at 100.
    fn thin_quote(dash: &mut Dashboard, at: u64, available: f64) {
        let quote = PaperMarketQuote::mid_or_mark(
            btc().instrument_id(),
            UnixMs::new(at),
            P::from_f64(99.9),
            P::from_f64(100.1),
        )
        .with_available_liquidity(
            Some(Qty::from_f64(available)),
            Some(Qty::from_f64(available)),
        );
        dash.paper.on_market_quote(quote, None, None).unwrap();
    }

    fn exit_key() -> String {
        format!(
            "sig1|EmaTrendFollowing|{}|{PAIR}|1h|{}|long|exit",
            &VERSION[..12],
            T0 + H1
        )
    }

    #[test]
    fn partial_exit_waits_for_the_rest_and_the_final_line_says_what_is_left() {
        let (dir, mut dash, mut link, mut inbox) = entered("r-part", limited_config());
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        let now = T0 + 2 * H1 + 30_000;
        thin_quote(&mut dash, now, 0.4);
        deliver(&mut link, &mut inbox, now);
        let link = tick(&mut dash, link, now);
        assert_eq!(position_qty(&dash), 60_000_000, "{:?}", outcomes(&link));
        // The partial state is a waiting line, not a final outcome: only the entry's line is there.
        assert_eq!(outcomes(&link).len(), 1, "{:?}", outcomes(&link));
        assert_eq!(
            link.practice_stuck
                .values()
                .next()
                .map(|s| s.reason.as_str()),
            Some("closed 0.4 of 1.0, 0.6 not filled yet")
        );
        assert_eq!(
            stop_count(&dash),
            1,
            "the stop stays until the position is flat"
        );

        // The next second sends the rest under a new key.
        let mut link = link;
        thin_quote(&mut dash, now + 1_000, 0.4);
        deliver(&mut link, &mut inbox, now + 1_000);
        let mut link = tick(&mut dash, link, now + 1_000);
        assert_eq!(position_qty(&dash), 20_000_000, "{:?}", outcomes(&link));
        let engine = dash.paper.engine().expect("engine");
        assert!(
            engine
                .client_order_id(&format!("{}|r2", exit_key()))
                .is_some()
        );

        // Past the exit's age nothing more is sent, and the one final line says what is left.
        let late = T0 + 3 * H1 + 1_000;
        thin_quote(&mut dash, late, 0.4);
        deliver(&mut link, &mut inbox, late);
        let link = tick(&mut dash, link, late);
        assert_eq!(position_qty(&dash), 20_000_000, "{:?}", outcomes(&link));
        assert_eq!(outcomes(&link).len(), 2, "{:?}", outcomes(&link));
        assert!(
            outcomes(&link)[0].contains("closed 0.8 of 1.0, 0.2 not filled yet"),
            "{:?}",
            outcomes(&link)
        );
        assert!(link.closes.is_empty());
        assert!(link.practice_stuck.values().any(|stuck| stuck.open));
        assert_eq!(stop_count(&dash), 1);
    }

    #[test]
    fn empty_book_sends_no_close_and_waits_for_size() {
        let (dir, mut dash, mut link, mut inbox) = entered("r-empty", limited_config());
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        let now = T0 + 2 * H1 + 30_000;
        let ledger = ledger_len(&dash);
        thin_quote(&mut dash, now, 0.0);
        deliver(&mut link, &mut inbox, now);
        let mut link = tick(&mut dash, link, now);
        assert_eq!(ledger_len(&dash), ledger, "{:?}", outcomes(&link));
        assert_eq!(position_qty(&dash), 100_000_000);
        assert_eq!(outcomes(&link).len(), 1, "{:?}", outcomes(&link));
        assert_eq!(
            link.practice_stuck
                .values()
                .next()
                .map(|s| s.reason.as_str()),
            Some("waiting: the order book has no size to close against")
        );

        thin_quote(&mut dash, now + 1_000, 2.0);
        deliver(&mut link, &mut inbox, now + 1_000);
        let link = tick(&mut dash, link, now + 1_000);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
        assert!(outcomes(&link)[0].contains("closed the position"));
        assert!(link.practice_stuck.is_empty());
    }

    #[test]
    fn exit_with_nothing_to_close_is_not_stuck() {
        let dir = TempDir::new("r-nothing");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_EXIT),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        assert!(outcomes(&link)[0].contains("no open position"));
        assert!(link.stuck.is_empty() && link.practice_stuck.is_empty());
    }

    #[test]
    fn live_stuck_exit_is_saved_and_clears_only_when_its_position_is_flat() {
        let dir = TempDir::new("r-live-stuck");
        write_worker(
            &dir.worker_file(),
            &[
                session_line(VERSION, "clean"),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut live = dash_with(limited_config());
        live.use_live_account_for_tests();
        quote(&mut live, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let mut link = tick(&mut live, link, ENTRY_NOW);
        assert_eq!(position_qty(&live), 100_000_000, "{:?}", outcomes(&link));

        // The exit is too late: the position stays open and the warning is saved.
        let late = T0 + 3 * H1 + 30_000;
        append_candle(&dir.worker_file(), &candle_line(T0 + H1, 100.0, LONG_EXIT));
        quote(&mut live, 100.0, late);
        deliver(&mut link, &mut inbox, late);
        let link = tick(&mut live, link, late);
        assert!(
            outcomes(&link)[0].contains("too old"),
            "{:?}",
            outcomes(&link)
        );
        assert!(link.stuck.values().any(|stuck| stuck.open));
        let path = dir.file("settings.json");
        assert_eq!(StrategyLink::open(path.clone()).settings.stuck.len(), 1);

        // After a restart the warning is still there, and a practice account does not clear it.
        let reopened = StrategyLink::open(path.clone());
        assert_eq!(reopened.stuck.len(), 1);
        let mut practice = dash_with(limited_config());
        quote(&mut practice, 100.0, late);
        let reopened = tick(&mut practice, reopened, late);
        assert_eq!(reopened.stuck.len(), 1);

        // Flat by hand on the live account: the warning clears and the settings follow.
        let manual = live.paper.engine_mut().expect("engine");
        manual
            .close_position_idempotent(
                "manual-close".to_owned(),
                btc().instrument_id(),
                UnixMs::new(late + 1_000),
                None,
            )
            .expect("flatten by hand");
        let reopened = tick(&mut live, reopened, late + 1_000);
        assert!(reopened.stuck.is_empty());
        assert!(StrategyLink::open(path).settings.stuck.is_empty());
    }

    #[test]
    fn approval_takes_the_freshest_file_of_the_row() {
        let dir = TempDir::new("r-fresh-approve");
        let behind = dir.file(FILE);
        let fresh = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h_b.live.jsonl");
        write_worker(
            &behind,
            &[session_line(VERSION, "clean"), candle_line(T0, 100.0, "")],
        );
        write_worker(
            &fresh,
            &[
                session_line(OTHER_VERSION, "clean"),
                candle_line(T0 + H1, 100.0, ""),
            ],
        );
        let now = T0 + 2 * H1 + 30_000;
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = StrategyLink::open(dir.file("settings.json"));
        deliver(&mut link, &mut inbox, now);
        let row = row_id("EmaTrendFollowing", PAIR, "1h");
        link.update(
            Message::SizeChanged(row.clone(), "100".to_owned()),
            UnixMs::new(now),
        );
        link.update(Message::Paper(row), UnixMs::new(now));
        assert_eq!(link.settings.approvals.len(), 1, "{:?}", link.notice);
        assert_eq!(link.settings.approvals[0].version, OTHER_VERSION);
    }

    /// A worker session with a take-profit table or a trailing stop. `exit_keys`
    /// adds the settings a current worker sends.
    fn rules_session_line(version: &str, roi: &str, trailing: bool, exit_keys: bool) -> String {
        let keys = if exit_keys {
            r#","trailing_stop_positive":null,"trailing_stop_positive_offset":0,"trailing_only_offset_is_reached":false,"ignore_roi_if_entry_signal":false"#
        } else {
            ""
        };
        format!(
            r#"{{"type":"session","schema":"flowsurface-live-v1","strategy":"EmaTrendFollowing","version":"{version}","pair":"{PAIR}","timeframe":"1h","stoploss":-0.06,"can_short":false,"lookahead":{{"status":"clean"}},"minimal_roi":{roi},"trailing_stop":{trailing}{keys},"not_modelled":[],"missing_data":[],"source":"binance-usdm","started_at":{T0}}}"#
        )
    }

    /// Entry at 100 on the first candle; the stoploss is 6% below.
    fn entered_with_rules(
        name: &str,
        roi: &str,
        trailing: bool,
    ) -> (TempDir, Dashboard, StrategyLink, LiveSignalInbox) {
        let dir = TempDir::new(name);
        write_worker(
            &dir.worker_file(),
            &[
                rules_session_line(VERSION, roi, trailing, true),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = link_with(&dir, approval(ApprovalMode::Paper, T0 - 1));
        let mut dash = dash_with(limited_config());
        quote(&mut dash, 100.0, ENTRY_NOW);
        deliver(&mut link, &mut inbox, ENTRY_NOW);
        let link = tick(&mut dash, link, ENTRY_NOW);
        assert_eq!(position_qty(&dash), 100_000_000, "{:?}", outcomes(&link));
        assert_eq!(stop_count(&dash), 1);
        (dir, dash, link, inbox)
    }

    fn reached_lines(link: &StrategyLink) -> Vec<String> {
        outcomes(link)
            .into_iter()
            .filter(|line| line.contains("reached"))
            .collect()
    }

    #[test]
    fn take_profit_closes_the_position_once_and_removes_its_stop() {
        let (_dir, mut dash, link, _inbox) = entered_with_rules("rule-roi", r#"{"0":0.05}"#, false);
        let at = ENTRY_NOW + 60_000;
        quote(&mut dash, 104.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 100_000_000, "below the take-profit");

        let at = ENTRY_NOW + 120_000;
        quote(&mut dash, 105.5, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
        assert_eq!(stop_count(&dash), 0);
        assert_eq!(reached_lines(&link).len(), 1, "{:?}", outcomes(&link));
        assert!(outcomes(&link)[0].ends_with(
            "EmaTrendFollowing BTC/USDT:USDT: take-profit (minimal_roi) reached, closed the position"
        ));

        let at = ENTRY_NOW + 180_000;
        quote(&mut dash, 110.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 0);
        assert_eq!(reached_lines(&link).len(), 1);
    }

    #[test]
    fn trailing_stop_closes_when_the_price_falls_back_from_its_peak() {
        let (_dir, mut dash, link, _inbox) = entered_with_rules("rule-trail", "{}", true);
        // The peak is 110, so the stop is 110 * 0.94 = 103.4.
        let at = ENTRY_NOW + 60_000;
        quote(&mut dash, 110.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 100_000_000);

        let at = ENTRY_NOW + 120_000;
        quote(&mut dash, 104.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 100_000_000, "above the trailing stop");

        let at = ENTRY_NOW + 180_000;
        quote(&mut dash, 103.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
        assert_eq!(stop_count(&dash), 0);
        assert!(outcomes(&link)[0].ends_with(
            "EmaTrendFollowing BTC/USDT:USDT: trailing stop reached, closed the position"
        ));
    }

    #[test]
    fn a_rule_exit_stays_latched_while_its_close_waits_for_the_book() {
        let (_dir, mut dash, link, _inbox) = entered_with_rules("rule-latch", "{}", true);
        let at = ENTRY_NOW + 60_000;
        quote(&mut dash, 110.0, at);
        let link = tick(&mut dash, link, at);

        // The stop is hit, but the book has no size to close against.
        let at = ENTRY_NOW + 120_000;
        thin_quote(&mut dash, at, 0.0);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 100_000_000, "{:?}", outcomes(&link));
        assert_eq!(
            link.practice_stuck
                .values()
                .next()
                .map(|s| s.reason.as_str()),
            Some("waiting: the order book has no size to close against")
        );

        // The price moves back above the stop. The exit still closes.
        let at = ENTRY_NOW + 180_000;
        quote(&mut dash, 112.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 0, "{:?}", outcomes(&link));
        assert_eq!(reached_lines(&link).len(), 1);
        assert!(link.practice_stuck.is_empty());
    }

    #[test]
    fn a_manual_position_is_not_closed_by_a_take_profit() {
        let (_dir, mut dash, link, _inbox) =
            entered_with_rules("rule-manual", r#"{"0":0.05}"#, false);
        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Sell);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("0.5".to_owned());
        dash.submit_paper_ticket().expect("manual sell");

        let at = ENTRY_NOW + 60_000;
        quote(&mut dash, 110.0, at);
        let link = tick(&mut dash, link, at);
        assert_eq!(position_qty(&dash), 50_000_000);
        assert!(reached_lines(&link).is_empty(), "{:?}", outcomes(&link));
    }

    #[test]
    fn approval_is_refused_for_an_old_worker_and_allowed_for_a_new_one() {
        let dir = TempDir::new("rule-approve");
        write_worker(
            &dir.worker_file(),
            &[
                rules_session_line(VERSION, r#"{"0":0.05}"#, false, false),
                candle_line(T0, 100.0, ""),
            ],
        );
        let now = T0 + 2 * H1 + 30_000;
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let mut link = StrategyLink::open(dir.file("settings.json"));
        deliver(&mut link, &mut inbox, now);
        let row = row_id("EmaTrendFollowing", PAIR, "1h");
        assert_eq!(
            link.files[0].entry_block,
            Some(RefusalReason::UnmodelledExitRules)
        );
        link.update(
            Message::SizeChanged(row.clone(), "100".to_owned()),
            UnixMs::new(now),
        );
        link.update(Message::Paper(row.clone()), UnixMs::new(now));
        assert!(link.settings.approvals.is_empty());
        assert!(
            link.notice
                .as_deref()
                .is_some_and(|text| text.contains("too old")),
            "{:?}",
            link.notice
        );

        // The worker restarted with the current settings: a new session line in a new file.
        let renewed = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h_b.live.jsonl");
        write_worker(
            &renewed,
            &[
                rules_session_line(OTHER_VERSION, r#"{"0":0.05}"#, false, true),
                candle_line(T0 + H1, 100.0, ""),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        deliver(&mut link, &mut inbox, now);
        link.update(Message::Paper(row), UnixMs::new(now));
        assert_eq!(link.settings.approvals.len(), 1, "{:?}", link.notice);
        assert_eq!(link.settings.approvals[0].version, OTHER_VERSION);
    }

    #[test]
    fn the_row_shows_the_exits_it_applies() {
        let dir = TempDir::new("rule-text");
        let path = dir.worker_file();
        write_worker(
            &path,
            &[rules_session_line(VERSION, r#"{"0":0.05}"#, true, true)],
        );
        let mut file = LiveSignalFile::new(&path);
        file.poll(ENTRY_NOW).expect("poll");
        let session = file.session().expect("session");
        assert_eq!(
            applied_text(session).as_deref(),
            Some("Exits: stop -6%, ROI levels, trailing stop")
        );
        assert_eq!(not_applied_text(session).as_deref(), None);

        write_worker(
            &path,
            &[rules_session_line(VERSION, r#"{"0":0.05}"#, true, false)],
        );
        let mut old = LiveSignalFile::new(&path);
        old.poll(ENTRY_NOW).expect("poll");
        let session = old.session().expect("session");
        assert_eq!(applied_text(session), None);
        assert_eq!(
            not_applied_text(session).as_deref(),
            Some(
                "Not applied on paper (the strategy's own exits only): ROI take-profit levels, trailing stop"
            )
        );
    }
}
