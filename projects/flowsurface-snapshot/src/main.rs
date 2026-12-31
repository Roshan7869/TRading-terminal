#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod autosave;
mod connector;
mod deferred;
mod layout;
mod logger;
mod market_intel;
mod modal;
mod notify;
#[cfg(feature = "parity-capture")]
mod parity_capture;
mod perf;
mod recording;
mod screen;
mod style;
mod theme;
mod version;
mod widget;
mod window;

use connector::client::DataSources;
use data::chart::kline::indicators::manifest;
use data::{layout::WindowSpec, sidebar};
use deferred::Deferred;
use layout::{LayoutId, configuration};
use modal::dashboard_modal;
use modal::{
    LayoutManager, ThemeEditor,
    audio::AudioStream,
    network_editor::{self, NetworkEditor},
};
use notify::Notifications;
use screen::dashboard::{self, Dashboard};
use theme::ThemeState;
use widget::{
    toast::{self, Toast},
    tooltip,
};

use iced::{
    Alignment, Element, Subscription, Task, keyboard, padding,
    widget::{
        button, column, container, pane_grid, row, rule, stack, text,
        tooltip::Position as TooltipPosition,
    },
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

fn main() {
    logger::install_panic_hook();

    if let Err(err) = logger::setup(cfg!(debug_assertions)) {
        logger::report_stderr(&format!("Failed to initialize logger: {err}"));
    }

    if let Err(error) = data::initialize_indicator_catalog() {
        logger::report_stderr(&error);
        std::process::exit(1);
    }

    std::thread::spawn(data::cleanup_old_market_data);

    let soak = match perf::soak_plan_from_env(|key| std::env::var(key).ok()) {
        Ok(plan) => plan.map(|plan| std::time::Duration::from_secs(plan.secs)),
        Err(error) => {
            logger::report_stderr(&error.to_string());
            std::process::exit(64);
        }
    };

    let boot = data::load_boot_settings();

    let daemon = iced::daemon(
        move || Flowsurface::new(boot, soak),
        Flowsurface::update,
        Flowsurface::view,
    )
    .settings(iced::Settings {
        antialiasing: boot.antialiasing,
        fonts: vec![
            Cow::Borrowed(style::AZERET_MONO_BYTES),
            Cow::Borrowed(style::ICONS_BYTES),
        ],
        default_text_size: style::text_size::BODY.into(),
        ..Default::default()
    })
    .title(Flowsurface::title)
    .theme(Flowsurface::theme)
    .scale_factor(Flowsurface::scale_factor)
    .subscription(Flowsurface::subscription);

    if let Err(err) = daemon.run() {
        let message = format!("Runtime error: {err}");
        log::error!("{message}");
        logger::report_stderr(&message);
    }
}

struct Flowsurface {
    main_window: window::Window,
    sidebar: screen::sidebar::Sidebar,
    layout_manager: LayoutManager,
    theme_editor: ThemeEditor,
    network_editor: NetworkEditor,
    data_sources: Arc<DataSources>,
    audio_stream: AudioStream,
    /// App-wide, shared by every layout.
    intel: market_intel::MarketIntel,
    settings: modal::settings::Settings,
    theme: ThemeState,
    notifications: Notifications,
    window_scale_factors: window::WindowScaleFactors,
    network: Deferred<data::Network>,
    market_sessions: std::cell::RefCell<dashboard::MarketSessions>,
    recording: recording::RecordingControl,
    boot_recovery_error: Option<String>,
    /// Corrupt saved state without a verified backup copy: every save of
    /// the saved state is inhibited so the original file stays untouched.
    inhibit_saves: bool,
    perf: perf::Perf,
    autosave: autosave::Autosave,
}

#[derive(Debug, Clone)]
enum Message {
    Sidebar(screen::sidebar::Message),
    MarketWsEvent((dashboard::MarketSession, exchange::Event)),
    Dashboard {
        /// If `None`, the active layout is used for the event.
        layout_id: Option<uuid::Uuid>,
        event: dashboard::Message,
    },
    Tick(std::time::Instant),
    /// Once a second, so alerts keep running while no window frames arrive
    /// (for example while minimized).
    IntelTick,
    WindowEvent(window::Event),
    ExitRequested(HashMap<window::Id, WindowSpec>),
    SaveStateRequested(HashMap<window::Id, WindowSpec>),
    AutosaveRequested(HashMap<window::Id, WindowSpec>),
    GoBack,
    RemoveNotification(usize),
    WindowScaleFactorUpdated {
        window: window::Id,
        scale_factor: window::WindowScaleFactor,
    },
    ThemeEditor(modal::theme_editor::Message),
    Settings(modal::settings::Message),
    NetworkEditor(modal::network_editor::Message),
    Layouts(modal::layout_manager::Message),
    SharedChartResources(manifest::Message),
    AudioStream(modal::audio::Message),
    Recording(recording::Message),
    Intel(market_intel::Message),
}

impl Flowsurface {
    fn new(boot: data::BootSettings, soak: Option<std::time::Duration>) -> (Self, Task<Message>) {
        let saved_state = layout::load_saved_state();

        let (main_window_id, open_main_window) = {
            let (position, size) = saved_state.window();
            let config = window::Settings {
                size,
                position,
                exit_on_close_request: false,
                ..window::settings()
            };
            window::open(config)
        };

        let data_sources = Arc::new(DataSources::new(&saved_state.network));

        let (sidebar, launch_sidebar) = screen::sidebar::Sidebar::new(
            &saved_state.sidebar,
            saved_state.cache_market_metadata,
            data_sources.exchange.clone(),
            data_sources.api_http.clone(),
        );

        let (audio_stream, audio_init_err) = AudioStream::new(saved_state.audio_cfg);

        let intel = market_intel::MarketIntel::new(
            connector::client::exchange_http_client(saved_state.network.proxy.as_ref()),
            market_intel::store::ALERTS_FILE.into(),
        );

        let settings = modal::settings::Settings::new(
            saved_state.timezone,
            saved_state.scale_factor,
            saved_state.volume_size_unit,
            boot,
        );
        let network = Deferred::new(saved_state.network);
        let perf = perf::Perf::new(soak);
        // A soak run ends without the normal shutdown, so it must not record.
        let recording = recording::RecordingControl::new(if perf.is_soak() {
            data::RecordingSettings::default()
        } else {
            saved_state.recording
        });

        let boot_recovery_error = saved_state.boot_origin.recovery_error();
        let inhibit_saves = saved_state.boot_origin.saves_inhibited();

        let mut state = Self {
            main_window: window::Window::new(main_window_id),
            layout_manager: saved_state.layout_manager,
            theme_editor: ThemeEditor::new(saved_state.custom_theme),
            boot_recovery_error,
            inhibit_saves,
            perf,
            autosave: autosave::Autosave::default(),
            window_scale_factors: window::WindowScaleFactors::new(main_window_id),
            audio_stream,
            intel,
            sidebar,
            data_sources,
            settings,
            theme: ThemeState::new(saved_state.theme),
            notifications: Notifications::new(),
            network_editor: NetworkEditor::new(&network),
            network,
            market_sessions: Default::default(),
            recording,
        };

        for diagnostic in data::chart::kline::indicators::catalog().diagnostics() {
            state.notifications.push(Toast::warn(format!(
                "Indicator source quarantined: {diagnostic}"
            )));
        }

        if let Some(err) = audio_init_err {
            state
                .notifications
                .push(Toast::error(format!("Audio disabled: {err}")));
        }

        if let Some(err) = state.intel.load_error() {
            state.notifications.push(Toast::error(err.to_string()));
        }

        if let Some(err) = state.boot_recovery_error.clone() {
            state
                .notifications
                .push(Toast::error(format!("Saved layout recovery: {err}")));
        }

        if state.layout_manager.layouts.is_empty() {
            log::error!("No layouts available after loading state; creating a default layout");
            state.layout_manager.ensure_layout();
        }

        let active_layout_id = state
            .layout_manager
            .active_layout_id()
            .or_else(|| {
                state
                    .layout_manager
                    .layouts
                    .first()
                    .map(|layout| &layout.id)
            })
            .map(|layout| layout.unique);

        let load_layout = active_layout_id
            .map(|uid| state.load_layout(uid, main_window_id))
            .unwrap_or_else(|| {
                log::error!("No active layout could be selected at startup");
                Task::none()
            });

        if state.layout_manager.active_layout_id().is_some()
            && let Err(err) = state.active_dashboard_mut().load_paper_journal_if_present()
        {
            state
                .notifications
                .push(Toast::error(format!("Paper journal load: {err}")));
        }

        let open_main_window = open_main_window.then(|window_id| {
            window::scale_factor(window_id, |window, scale_factor| {
                Message::WindowScaleFactorUpdated {
                    window,
                    scale_factor,
                }
            })
        });

        let start_soak = if state.perf.is_soak() {
            // A soak run must not depend on an exchange being reachable.
            Task::done(Message::Layouts(
                modal::layout_manager::Message::OpenDemoWorkspace,
            ))
        } else {
            Task::none()
        };

        (
            state,
            open_main_window
                .chain(load_layout)
                .chain(start_soak)
                .chain(launch_sidebar.map(Message::Sidebar)),
        )
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let started = std::time::Instant::now();
        let task = self.handle_message(message);
        self.perf.record_update(started.elapsed());
        task
    }

    fn handle_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::MarketWsEvent((session, event)) => {
                let layout = self.layout_manager.active_layout_id().map(|id| id.unique);
                if !self.market_sessions.borrow().accepts(layout, session) {
                    return Task::none();
                }
                let generation = session.generation;
                self.recording.submit(&event);
                let main_window_id = self.main_window.id;
                if self.layout_manager.active_layout_id().is_none() {
                    return Task::none();
                }
                let dashboard = self.active_dashboard_mut();

                match event {
                    exchange::Event::Connected(_streams) => {}
                    exchange::Event::Disconnected(streams, reason) => {
                        log::info!("a stream disconnected from WS: {reason:?}");
                        dashboard.mark_live_disconnected(
                            main_window_id,
                            Some(&streams),
                            generation,
                        );
                    }
                    exchange::Event::DepthReceived(stream, update_t, depth, meta) => {
                        let task = dashboard.ingest_live_depth(
                            &stream,
                            update_t,
                            depth,
                            meta,
                            main_window_id,
                        );
                        return self.map_dashboard_task(task, None);
                    }
                    exchange::Event::TradesReceived(stream, update_t, buffer, meta) => {
                        let (accepted, task) = dashboard.ingest_live_trades_with_status(
                            &stream,
                            &buffer,
                            update_t,
                            meta,
                            main_window_id,
                        );

                        if accepted
                            && let Some(msg) = self.audio_stream.try_play_sound(&stream, &buffer)
                        {
                            self.notifications.push(Toast::error(msg));
                        }

                        return self.map_dashboard_task(task, None);
                    }
                    exchange::Event::KlineReceived(stream, kline, meta) => {
                        let (accepted, task) = dashboard.ingest_live_kline_with_status(
                            &stream,
                            &kline,
                            meta,
                            main_window_id,
                        );
                        if accepted {
                            self.observe_live_kline(&stream, &kline);
                        }
                        return self.map_dashboard_task(task, None);
                    }
                }
            }
            Message::Tick(now) => {
                if let perf::TickOutcome::SoakFinished(report) = self.perf.on_frame(now) {
                    let context = match self.layout_manager.active_dashboard() {
                        Some(dashboard) => {
                            dashboard.observe_run_context(report.feed_delivered_events.unwrap_or(0))
                        }
                        None => data::perf::RunContext {
                            feed_source: "unknown".to_string(),
                            pane_feed_sources: Vec::new(),
                            pane_count: 0,
                            scanner_open: false,
                            feed_events_delivered: report.feed_delivered_events.unwrap_or(0),
                        },
                    };
                    std::process::exit(perf::finish_soak(&report, &context));
                }

                let main_window_id = self.main_window.id;
                let data_sources = Arc::clone(&self.data_sources);
                if self.layout_manager.active_layout_id().is_none() {
                    return Task::none();
                }

                let task = self
                    .active_dashboard_mut()
                    .tick(now, &data_sources, main_window_id);
                let task = self.map_dashboard_task(task, None);
                let recording = self.recording.tick(now).map(Message::Recording);
                let mut tasks = vec![task, self.tick_intel(), recording];
                if !self.inhibit_saves && !self.perf.is_soak() && self.autosave.is_due(now) {
                    tasks.push(self.collect_specs(Message::AutosaveRequested));
                }
                return Task::batch(tasks);
            }
            Message::IntelTick => {
                if self.layout_manager.active_layout_id().is_some() {
                    // Once a second, so signals are processed even when no frame is drawn.
                    let toasts = self
                        .active_dashboard_mut()
                        .strategy_link_tick(exchange::UnixMs::now());
                    for toast in toasts {
                        self.notifications.push(toast);
                    }
                    return self.tick_intel();
                }
            }
            Message::WindowEvent(event) => return self.handle_window_event(event),
            Message::WindowScaleFactorUpdated {
                window,
                scale_factor,
            } => {
                self.window_scale_factors.set(window, scale_factor);
            }
            Message::ExitRequested(windows) => {
                self.recording.shutdown();
                for layout in &mut self.layout_manager.layouts {
                    layout.dashboard.shut_down_research();
                }
                self.save_state_to_disk(&windows);
                return iced::exit();
            }
            Message::Recording(message) => {
                let persist = matches!(
                    message,
                    recording::Message::ToggleRecording | recording::Message::ToggleRawFrames
                );
                let task = self.recording.update(message).map(Message::Recording);
                return if persist {
                    task.chain(self.save_now())
                } else {
                    task
                };
            }
            Message::SaveStateRequested(windows) => {
                self.save_state_to_disk(&windows);
            }
            Message::AutosaveRequested(windows) => {
                if self.layout_manager.active_layout_id().is_some() {
                    match self.serialize_state(&windows) {
                        Ok(json) => self.autosave.write_if_changed(json),
                        Err(e) => log::error!("Failed to serialize layout: {e}"),
                    }
                }
            }
            Message::GoBack => {
                let main_window = self.main_window.id;

                if self.sidebar.active_menu().is_some() {
                    self.sidebar.set_menu(None);
                } else {
                    if self.active_dashboard_mut().go_back(main_window) {
                        return Task::none();
                    } else if self.active_dashboard().focus.is_some() {
                        self.active_dashboard_mut().clear_focus();
                    } else {
                        self.sidebar.hide_tickers_table();
                    }
                }
            }
            Message::Dashboard {
                layout_id: id,
                event: msg,
            } => {
                let Some(active_layout) = self.layout_manager.active_layout_id() else {
                    log::error!("No active layout to handle dashboard message");
                    return Task::none();
                };

                let main_window = self.main_window;
                let active_layout_id = active_layout.unique;
                let layout_id = id.unwrap_or(active_layout_id);

                let Some((main_task, event)) = self.layout_manager.update_dashboard(
                    msg,
                    &main_window,
                    &layout_id,
                    &self.data_sources,
                ) else {
                    return Task::none();
                };

                let additional_task = match event {
                    Some(dashboard::Event::OpenUrlRequested(url)) => {
                        self.open_url(&url);
                        Task::none()
                    }
                    Some(dashboard::Event::Notification(toast)) => {
                        self.notifications.push(toast);
                        Task::none()
                    }
                    Some(dashboard::Event::ResolveStreams { pane_id, streams }) => {
                        let tickers_info = self.sidebar.tickers_info();

                        let resolved_streams =
                            streams.into_iter().try_fold(vec![], |mut acc, persist| {
                                let resolver =
                                    |t: &exchange::Ticker| tickers_info.get(t).and_then(|opt| *opt);

                                match persist.into_stream_kinds(resolver) {
                                    Ok(mut resolved) => {
                                        acc.append(&mut resolved);
                                        Ok(acc)
                                    }
                                    Err(err) => Err(err),
                                }
                            });

                        match resolved_streams {
                            Ok(resolved) => {
                                if resolved.is_empty() {
                                    Task::none()
                                } else {
                                    let task = self
                                        .layout_manager
                                        .mut_dashboard(layout_id)
                                        .map(|dashboard| {
                                            dashboard.resolve_streams(
                                                main_window.id,
                                                pane_id,
                                                resolved,
                                            )
                                        })
                                        .unwrap_or_else(Task::none);
                                    self.map_dashboard_task(task, Some(layout_id))
                                }
                            }
                            Err(err) => {
                                if self.sidebar.is_metadata_loading() {
                                    // Metadata fetches are still in flight
                                    log::debug!(
                                        "Deferring stream resolution for pane {pane_id}: metadata still loading ({err})"
                                    );
                                } else if let Some(dashboard) =
                                    self.layout_manager.mut_dashboard(layout_id)
                                {
                                    log::debug!("Blocking streams for pane {pane_id}: {err}");
                                    dashboard.block_streams(
                                        main_window.id,
                                        pane_id,
                                        format!("Metadata not available: {err}"),
                                    );
                                }
                                Task::none()
                            }
                        }
                    }
                    Some(dashboard::Event::OpenNetworkSettings) => {
                        return self.update(Message::Sidebar(
                            screen::sidebar::Message::ToggleSidebarMenu(Some(
                                sidebar::Menu::Network,
                            )),
                        ));
                    }
                    Some(dashboard::Event::RequestPalette) => {
                        let theme = self.theme.current().clone();

                        if let Some(dashboard) = self.layout_manager.mut_dashboard(layout_id) {
                            dashboard.theme_updated(main_window.id, &theme);
                        }

                        Task::none()
                    }
                    Some(dashboard::Event::PresetCommand {
                        window,
                        pane,
                        command,
                    }) => {
                        self.layout_manager.apply_preset_command(
                            main_window.id,
                            layout_id,
                            window,
                            pane,
                            command,
                        );
                        Task::none()
                    }
                    Some(dashboard::Event::IndicatorCatalog(message)) => {
                        self.update_shared_chart_resources(message)
                    }
                    Some(dashboard::Event::OpenDemoWorkspace) => {
                        return self.update(Message::Layouts(
                            modal::layout_manager::Message::OpenDemoWorkspace,
                        ));
                    }
                    Some(dashboard::Event::Recording(message)) => {
                        self.update(Message::Recording(message))
                    }
                    Some(dashboard::Event::Intel(message)) => self.update(Message::Intel(message)),
                    None => Task::none(),
                };

                return self
                    .map_dashboard_task(main_task, Some(layout_id))
                    .chain(additional_task);
            }
            Message::Intel(message) => {
                if let Some(market_intel::Action::OpenTicker(ticker)) =
                    self.intel.update(message, exchange::UnixMs::now())
                {
                    return self.open_ticker(ticker);
                }
            }
            Message::RemoveNotification(index) => {
                self.notifications.remove(index);
            }
            Message::SharedChartResources(message) => {
                return self.update_shared_chart_resources(message);
            }
            Message::Layouts(message) => {
                let action = self.layout_manager.update(message);

                match action {
                    Some(modal::layout_manager::Action::Select(layout)) => {
                        let active_popout_keys = self
                            .active_dashboard()
                            .popout
                            .keys()
                            .copied()
                            .collect::<Vec<_>>();

                        let window_tasks = Task::batch(
                            active_popout_keys
                                .iter()
                                .map(|&popout_id| window::close::<window::Id>(popout_id))
                                .collect::<Vec<_>>(),
                        )
                        .discard();

                        let old_layout_id = self
                            .layout_manager
                            .active_layout_id()
                            .map(|layout| layout.unique)
                            .expect("No active layout");

                        return self
                            .map_dashboard_task(
                                window::collect_window_specs(
                                    active_popout_keys,
                                    dashboard::Message::SavePopoutSpecs,
                                ),
                                Some(old_layout_id),
                            )
                            .chain(window_tasks)
                            .chain(self.load_layout(layout, self.main_window.id));
                    }
                    Some(modal::layout_manager::Action::Clone(id)) => {
                        let manager = &mut self.layout_manager;

                        let source_data = manager.get(id).map(|layout| {
                            (
                                layout.id.name.clone(),
                                data::Dashboard::from(&layout.dashboard),
                            )
                        });

                        if let Some((name, ser_dashboard)) = source_data {
                            let new_uid = uuid::Uuid::new_v4();
                            let new_layout = LayoutId {
                                unique: new_uid,
                                name: manager.ensure_unique_name(&name, new_uid),
                            };

                            let mut popout_windows = Vec::new();

                            for (pane, window_spec) in &ser_dashboard.popout {
                                let configuration = configuration(pane.clone());
                                popout_windows.push((configuration, *window_spec));
                            }

                            let dashboard = Dashboard::from_config(
                                configuration(ser_dashboard.pane.clone()),
                                popout_windows,
                                ser_dashboard.chart_settings,
                            );

                            manager.insert_layout(new_layout.clone(), dashboard);
                        }
                    }
                    None => {}
                }
            }
            Message::AudioStream(message) => {
                if let Some(event) = self.audio_stream.update(message) {
                    match event {
                        modal::audio::UpdateEvent::RetryFailed(err) => {
                            self.notifications
                                .push(Toast::error(format!("Audio still unavailable: {err}")));
                        }
                        modal::audio::UpdateEvent::RetrySucceeded => {
                            self.notifications.push(Toast::info(
                                "Audio output re-initialized successfully".to_string(),
                            ));
                        }
                    }
                }
            }
            Message::ThemeEditor(msg) => {
                let action = self.theme_editor.update(msg, self.theme.current());

                match action {
                    Some(modal::theme_editor::Action::Exit) => {
                        self.sidebar.set_menu(Some(sidebar::Menu::Settings));
                    }
                    Some(modal::theme_editor::Action::UpdateTheme(theme)) => {
                        self.replace_theme(theme);
                    }
                    None => {}
                }
            }
            Message::Settings(message) => {
                use modal::settings::Action;

                match self.settings.update(message) {
                    Some(Action::Persist) => return self.save_now(),
                    Some(Action::ThemeSelected(theme)) => {
                        self.theme_editor.reset_input();
                        self.replace_theme(theme);
                    }
                    Some(Action::SetMetadataCaching(enabled)) => {
                        self.sidebar.set_cache_enabled(enabled);
                    }
                    Some(Action::SetShowSparklines(enabled)) => {
                        if let Some(task) = self.sidebar.set_show_sparklines(enabled) {
                            return task.map(Message::Sidebar);
                        }
                    }
                    Some(Action::RefreshMetadata) => {
                        if let Some(task) = self.sidebar.force_refresh_metadata() {
                            return task.map(Message::Sidebar);
                        }
                    }
                    Some(Action::OpenDataFolder) => {
                        if let Err(err) = data::open_data_folder() {
                            self.notifications
                                .push(Toast::error(format!("Failed to open data folder: {err}")));
                        }
                    }
                    Some(Action::OpenUrl(url)) => self.open_url(url.as_ref()),
                    Some(Action::Sidebar(message)) => {
                        return self.update(Message::Sidebar(message));
                    }
                    None => {}
                }
            }
            Message::NetworkEditor(msg) => {
                let action = self.network_editor.update(msg);

                match action {
                    Some(network_editor::Action::ApplyProxy(ref proxy)) => {
                        if let Some(proxy) = proxy {
                            data::config::auth::save_proxy_auth(proxy);
                        } else if let Some(ref old_proxy) = self.network.wanted().proxy {
                            data::config::auth::delete_proxy_auth(old_proxy);
                        }

                        self.network.set_wanted(data::Network {
                            proxy: proxy.clone(),
                            ..self.network.wanted().clone()
                        });

                        return self.save_now();
                    }
                    Some(network_editor::Action::ApplyServerConfig {
                        mode,
                        url,
                        auth_token,
                        extra_ca_file,
                    }) => {
                        if let Some(ref url) = url
                            && let Some(ref token) = auth_token
                        {
                            data::config::auth::save_server_token(url, token);
                        } else if let Some(ref old_url) = self.network.wanted().server_url {
                            data::config::auth::delete_server_token(old_url);
                        }

                        self.network.set_wanted(data::Network {
                            server_url: url,
                            server_auth_token: auth_token,
                            server_extra_ca_file: extra_ca_file,
                            trade_fetch_mode: mode,
                            ..self.network.wanted().clone()
                        });

                        return self.save_now();
                    }
                    Some(network_editor::Action::Exit) => {
                        self.sidebar.set_menu(Some(sidebar::Menu::Settings));
                    }
                    None => {}
                }
            }
            Message::Sidebar(message) => {
                let (task, action) = self.sidebar.update(message);

                match action {
                    Some(screen::sidebar::Action::MenuChanged(Some(sidebar::Menu::Network))) => {
                        self.network_editor = NetworkEditor::new(&self.network);
                    }
                    Some(screen::sidebar::Action::MenuChanged(_)) => {}
                    Some(screen::sidebar::Action::TickerSelected(ticker_info, content)) => {
                        let main_window_id = self.main_window.id;
                        let data_sources = Arc::clone(&self.data_sources);
                        if self.layout_manager.active_layout_id().is_none() {
                            return task.map(Message::Sidebar);
                        }

                        let dashboard_task = {
                            if let Some(kind) = content {
                                self.active_dashboard_mut().init_focused_pane(
                                    &data_sources,
                                    main_window_id,
                                    ticker_info,
                                    kind,
                                )
                            } else {
                                self.active_dashboard_mut().switch_tickers_in_group(
                                    &data_sources,
                                    main_window_id,
                                    ticker_info,
                                )
                            }
                        };

                        return self.map_dashboard_task(dashboard_task, None);
                    }
                    Some(screen::sidebar::Action::ErrorOccurred(err)) => {
                        self.notifications.push(Toast::error(err.to_string()));
                    }
                    None => {}
                }

                return task.map(Message::Sidebar);
            }
        }
        Task::none()
    }

    fn tick_intel(&mut self) -> Task<Message> {
        let dashboard = self.active_dashboard();
        let drawer = dashboard.drawer_open_kind();
        let demo = dashboard.is_demo_active();
        let tickers = self.sidebar.tickers_info();

        let output = self.intel.tick(
            exchange::UnixMs::now(),
            &market_intel::Context {
                drawer,
                demo,
                ticker_info: &|ticker| tickers.get(ticker).copied().flatten(),
            },
        );

        if !output.fired.is_empty() {
            // A no-op without an output device.
            if let Err(err) = self.audio_stream.play(audio::SoundType::HardBuy) {
                log::warn!("Alert sound failed: {err}");
            }
        }
        for entry in output.fired {
            self.notifications
                .push(Toast::info(format!("Alert: {}", entry.summary)));
        }

        Task::batch(
            output
                .requests
                .into_iter()
                .map(|request| self.intel.run(request, &self.data_sources.exchange)),
        )
        .map(Message::Intel)
    }

    fn observe_live_kline(
        &mut self,
        stream: &exchange::adapter::StreamKind,
        kline: &exchange::Kline,
    ) {
        let exchange::adapter::StreamKind::Kline {
            ticker_info,
            timeframe,
        } = stream
        else {
            return;
        };
        let ticker = ticker_info.ticker;
        let now = exchange::UnixMs::now();
        self.intel.on_live_kline(ticker, *timeframe, kline, now);

        if self.intel.wants_absorption(ticker, *timeframe) {
            let series = self
                .layout_manager
                .active_layout_id()
                .and_then(|layout| self.layout_manager.get(layout.unique))
                .and_then(|layout| layout.dashboard.live_kline_series(ticker, *timeframe));
            if let Some(series) = series {
                self.intel.on_chart_series(ticker, *timeframe, series, now);
            }
        }
    }

    /// Opens a ticker the way a pick in the tickers table does.
    fn open_ticker(&mut self, ticker: exchange::Ticker) -> Task<Message> {
        let Some(info) = self.sidebar.tickers_info().get(&ticker).copied().flatten() else {
            self.notifications.push(Toast::warn(format!(
                "Ticker metadata not available for {}",
                ticker.display_as_str()
            )));
            return Task::none();
        };
        if self.layout_manager.active_layout_id().is_none() {
            return Task::none();
        }

        let main_window_id = self.main_window.id;
        let data_sources = Arc::clone(&self.data_sources);
        let task = self.active_dashboard_mut().switch_tickers_in_group(
            &data_sources,
            main_window_id,
            info,
        );
        self.map_dashboard_task(task, None)
    }

    fn save_now(&self) -> Task<Message> {
        if self.inhibit_saves {
            log::error!("Saving inhibited: corrupt saved state has no verified backup copy.");
            return Task::none();
        }

        self.collect_specs(Message::SaveStateRequested)
    }

    fn collect_specs(
        &self,
        message: fn(HashMap<window::Id, WindowSpec>) -> Message,
    ) -> Task<Message> {
        let mut active_windows: Vec<window::Id> =
            self.active_dashboard().popout.keys().copied().collect();
        active_windows.push(self.main_window.id);

        window::collect_window_specs(active_windows, message)
    }

    fn view(&self, id: window::Id) -> Element<'_, Message> {
        let dashboard = self.active_dashboard();
        let sidebar_pos = self.sidebar.position();

        let pixel_ratio = self
            .window_scale_factors
            .pixel_ratio_for_window(id, self.settings.scale_factor);

        let tickers_table = &self.sidebar.tickers_table;

        let content: Element<'_, Message> = if id == self.main_window.id {
            let sidebar_view = self
                .sidebar
                .view(self.audio_stream.volume())
                .map(Message::Sidebar);
            let workspace_name = self
                .layout_manager
                .active_layout_id()
                .map(|layout| layout.name.as_str())
                .unwrap_or("—");
            let dashboard_view = dashboard
                .view(
                    &self.main_window,
                    tickers_table,
                    self.settings.timezone,
                    pixel_ratio,
                    &self.theme,
                    self.layout_manager.chart_resources(),
                    workspace_name,
                    self.recording.view(),
                    &self.intel,
                )
                .map(move |msg| Message::Dashboard {
                    layout_id: None,
                    event: msg,
                });

            let header_title = {
                #[cfg(target_os = "macos")]
                {
                    iced::widget::center(
                        text("FLOWSURFACE")
                            .font(iced::Font {
                                weight: iced::font::Weight::Bold,
                                ..Default::default()
                            })
                            .size(crate::style::text_size::TITLE)
                            .style(style::title_text),
                    )
                    .height(20)
                    .align_y(Alignment::Center)
                    .padding(padding::top(4))
                }
                #[cfg(not(target_os = "macos"))]
                {
                    column![]
                }
            };

            let dashboard_row = match sidebar_pos {
                sidebar::Position::Left => row![sidebar_view, dashboard_view],
                sidebar::Position::Right => row![dashboard_view, sidebar_view],
            };

            let mut base = column![header_title];
            if let Some(err) = &self.boot_recovery_error {
                base = base.push(
                    container(text(format!("Saved layout recovery: {err}")))
                        .padding(8)
                        .width(iced::Length::Fill),
                );
            }
            let base = base.push(dashboard_row.spacing(4).padding(8));

            let mut layers = stack![base];
            if let Some(menu) = self.sidebar.active_menu() {
                layers = layers.push(self.view_modal(dashboard, menu));
            }
            layers.into()
        } else {
            container(
                dashboard
                    .view_window(
                        id,
                        &self.main_window,
                        tickers_table,
                        self.settings.timezone,
                        pixel_ratio,
                        &self.theme,
                        self.layout_manager.chart_resources(),
                    )
                    .map(move |msg| Message::Dashboard {
                        layout_id: None,
                        event: msg,
                    }),
            )
            .padding(padding::top(style::TITLE_PADDING_TOP))
            .into()
        };

        toast::Manager::new(
            content,
            self.notifications.toasts(),
            match sidebar_pos {
                sidebar::Position::Left => Alignment::Start,
                sidebar::Position::Right => Alignment::End,
            },
            Message::RemoveNotification,
        )
        .into()
    }

    fn theme(&self, _window: window::Id) -> iced_core::Theme {
        self.theme.current().clone()
    }

    fn title(&self, _window: window::Id) -> String {
        if let Some(id) = self.layout_manager.active_layout_id() {
            format!("Flowsurface [{}]", id.name)
        } else {
            "Flowsurface".to_string()
        }
    }

    fn scale_factor(&self, _window: window::Id) -> f32 {
        self.settings.scale_factor.into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let window_events = window::events().map(Message::WindowEvent);
        let sidebar = self.sidebar.subscription().map(Message::Sidebar);

        let exchange_streams = self
            .active_dashboard()
            .market_subscriptions(
                &self.data_sources.exchange,
                self.layout_manager.active_layout_id().map(|id| id.unique),
                &mut self.market_sessions.borrow_mut(),
            )
            .map(Message::MarketWsEvent);

        let tick = iced::window::frames().map(Message::Tick);
        // Frames stop while the window is minimized, so alerts get their own clock.
        let intel_tick =
            iced::time::every(std::time::Duration::from_secs(1)).map(|_| Message::IntelTick);

        let hotkeys = keyboard::listen().filter_map(|event| {
            let keyboard::Event::KeyPressed { key, .. } = event else {
                return None;
            };
            match key {
                keyboard::Key::Named(keyboard::key::Named::Escape) => Some(Message::GoBack),
                _ => None,
            }
        });

        let liquidations = self
            .intel
            .liquidation_subscription(&self.data_sources.exchange)
            .map(Message::Intel);

        Subscription::batch(vec![
            liquidations,
            exchange_streams,
            sidebar,
            window_events,
            tick,
            intel_tick,
            hotkeys,
            perf::input_subscription(),
        ])
    }

    fn active_dashboard(&self) -> &Dashboard {
        let active_layout = self
            .layout_manager
            .active_layout_id()
            .expect("No active layout");
        self.layout_manager
            .get(active_layout.unique)
            .map(|layout| &layout.dashboard)
            .expect("No active dashboard")
    }

    fn active_dashboard_mut(&mut self) -> &mut Dashboard {
        let active_layout = self
            .layout_manager
            .active_layout_id()
            .expect("No active layout");
        self.layout_manager
            .get_mut(active_layout.unique)
            .map(|layout| &mut layout.dashboard)
            .expect("No active dashboard")
    }

    fn update_shared_chart_resources(&mut self, message: manifest::Message) -> Task<Message> {
        self.layout_manager
            .update_chart_resources(message, &self.data_sources.api_http)
            .map(Message::SharedChartResources)
    }

    fn map_dashboard_task(
        &self,
        task: Task<dashboard::Message>,
        layout_id: Option<uuid::Uuid>,
    ) -> Task<Message> {
        let Some(layout_id) = layout_id.or_else(|| {
            self.layout_manager
                .active_layout_id()
                .map(|layout| layout.unique)
        }) else {
            return Task::none();
        };

        task.map(move |event| Message::Dashboard {
            layout_id: Some(layout_id),
            event,
        })
    }

    fn open_url(&mut self, url: &str) {
        if let Err(err) = data::open_url(url) {
            self.notifications
                .push(Toast::error(format!("Failed to open link: {err}")));
        }
    }

    fn replace_theme(&mut self, theme: iced_core::Theme) {
        if !self.theme.replace(theme.clone()) {
            return;
        }

        let main_window = self.main_window.id;
        self.active_dashboard_mut()
            .theme_updated(main_window, &theme);
        self.sidebar.theme_updated();
    }

    fn handle_window_event(&mut self, event: window::Event) -> Task<Message> {
        match event {
            window::Event::Opened(window_id) => {
                window::scale_factor(window_id, |window, scale_factor| {
                    Message::WindowScaleFactorUpdated {
                        window,
                        scale_factor,
                    }
                })
            }
            window::Event::Rescaled(window_id, scale_factor) => {
                self.window_scale_factors.set(window_id, scale_factor);
                Task::none()
            }
            window::Event::CloseRequested(window_id) => {
                let main_window = self.main_window.id;

                if window_id != main_window {
                    self.window_scale_factors.remove(window_id);
                    self.active_dashboard_mut().popout.remove(&window_id);
                    return window::close(window_id);
                }

                let dashboard = self.active_dashboard_mut();

                let mut active_windows = dashboard
                    .popout
                    .keys()
                    .copied()
                    .collect::<Vec<window::Id>>();
                active_windows.push(main_window);

                window::collect_window_specs(active_windows, Message::ExitRequested)
            }
        }
    }

    fn load_layout(&mut self, layout_uid: uuid::Uuid, main_window: window::Id) -> Task<Message> {
        if let Err(err) = self.layout_manager.set_active_layout(layout_uid) {
            log::error!("Failed to set active layout: {}", err);
            return Task::none();
        }
        self.layout_manager.move_paper_session(layout_uid);

        self.layout_manager
            .park_inactive_layouts(layout_uid, main_window);

        let task = self
            .layout_manager
            .get_mut(layout_uid)
            .map(|layout| layout.dashboard.load_layout(main_window));

        task.map(|task| self.map_dashboard_task(task, Some(layout_uid)))
            .unwrap_or_else(|| {
                log::error!("Active layout missing after selection: {}", layout_uid);
                Task::none()
            })
    }

    fn view_modal<'a>(
        &'a self,
        dashboard: &'a Dashboard,
        menu: sidebar::Menu,
    ) -> Element<'a, Message> {
        let sidebar_pos = self.sidebar.position();

        match menu {
            sidebar::Menu::Settings => {
                let settings_modal = self
                    .settings
                    .view(
                        &self.theme,
                        self.theme_editor.custom_theme.as_ref(),
                        &self.sidebar,
                        sidebar_pos,
                    )
                    .map(Message::Settings);

                let (align_x, padding) = match sidebar_pos {
                    sidebar::Position::Left => (Alignment::Start, padding::left(44).bottom(4)),
                    sidebar::Position::Right => (Alignment::End, padding::right(44).bottom(4)),
                };

                dashboard_modal(
                    settings_modal,
                    Message::Sidebar(screen::sidebar::Message::ToggleSidebarMenu(None)),
                    padding,
                    Alignment::End,
                    align_x,
                )
            }
            sidebar::Menu::Layout => {
                let main_window = self.main_window.id;

                let manage_pane = if let Some((window_id, pane_id)) = dashboard.focus {
                    let selected_pane_str =
                        if let Some(state) = dashboard.get_pane(main_window, window_id, pane_id) {
                            let link_group_name: String =
                                state.link_group.as_ref().map_or_else(String::new, |g| {
                                    " - Group ".to_string() + &g.to_string()
                                });

                            state.content.to_string() + &link_group_name
                        } else {
                            "".to_string()
                        };

                    let is_main_window = window_id == main_window;

                    let reset_pane_button = {
                        let btn = button(text("Reset").align_x(Alignment::Center))
                            .width(iced::Length::Fill);
                        if is_main_window {
                            let dashboard_msg = Message::Dashboard {
                                layout_id: None,
                                event: dashboard::Message::Pane(
                                    main_window,
                                    dashboard::pane::Message::ReplacePane(pane_id),
                                ),
                            };

                            btn.on_press(dashboard_msg)
                        } else {
                            btn
                        }
                    };
                    let split_pane_button = {
                        let btn = button(text("Split").align_x(Alignment::Center))
                            .width(iced::Length::Fill);
                        if is_main_window {
                            let dashboard_msg = Message::Dashboard {
                                layout_id: None,
                                event: dashboard::Message::Pane(
                                    main_window,
                                    dashboard::pane::Message::SplitPane(
                                        pane_grid::Axis::Horizontal,
                                        pane_id,
                                    ),
                                ),
                            };
                            btn.on_press(dashboard_msg)
                        } else {
                            btn
                        }
                    };

                    column![
                        text(selected_pane_str),
                        row![
                            tooltip(
                                reset_pane_button,
                                if is_main_window {
                                    Some("Reset selected pane")
                                } else {
                                    None
                                },
                                TooltipPosition::Top,
                            ),
                            tooltip(
                                split_pane_button,
                                if is_main_window {
                                    Some("Split selected pane horizontally")
                                } else {
                                    None
                                },
                                TooltipPosition::Top,
                            ),
                        ]
                        .spacing(8)
                    ]
                    .spacing(8)
                } else {
                    let reset_pane_button =
                        button(text("Reset").align_x(Alignment::Center)).width(iced::Length::Fill);
                    let split_pane_button =
                        button(text("Split").align_x(Alignment::Center)).width(iced::Length::Fill);

                    column![
                        text("No pane selected"),
                        row![
                            tooltip(reset_pane_button, None, TooltipPosition::Top),
                            tooltip(split_pane_button, None, TooltipPosition::Top),
                        ]
                        .spacing(8)
                    ]
                    .spacing(8)
                };

                let manage_layout_modal = {
                    let col = column![
                        manage_pane,
                        rule::horizontal(1.0).style(style::split_ruler),
                        self.layout_manager.view().map(Message::Layouts)
                    ]
                    .spacing(20);

                    container(col.align_x(Alignment::Center))
                        .width(260)
                        .padding(24)
                        .style(style::dashboard_modal)
                };

                let (align_x, padding) = match sidebar_pos {
                    sidebar::Position::Left => (Alignment::Start, padding::left(44).top(40)),
                    sidebar::Position::Right => (Alignment::End, padding::right(44).top(40)),
                };

                dashboard_modal(
                    manage_layout_modal,
                    Message::Sidebar(screen::sidebar::Message::ToggleSidebarMenu(None)),
                    padding,
                    Alignment::Start,
                    align_x,
                )
            }
            sidebar::Menu::Audio => {
                let (align_x, padding) = match sidebar_pos {
                    sidebar::Position::Left => (Alignment::Start, padding::left(44).top(76)),
                    sidebar::Position::Right => (Alignment::End, padding::right(44).top(76)),
                };

                let trade_streams_list = dashboard.streams.trade_streams(None);

                dashboard_modal(
                    self.audio_stream
                        .view(trade_streams_list)
                        .map(Message::AudioStream),
                    Message::Sidebar(screen::sidebar::Message::ToggleSidebarMenu(None)),
                    padding,
                    Alignment::Start,
                    align_x,
                )
            }
            sidebar::Menu::ThemeEditor => {
                let (align_x, padding) = match sidebar_pos {
                    sidebar::Position::Left => (Alignment::Start, padding::left(44).bottom(4)),
                    sidebar::Position::Right => (Alignment::End, padding::right(44).bottom(4)),
                };

                dashboard_modal(
                    self.theme_editor
                        .view(self.theme.current())
                        .map(Message::ThemeEditor),
                    Message::Sidebar(screen::sidebar::Message::ToggleSidebarMenu(None)),
                    padding,
                    Alignment::End,
                    align_x,
                )
            }
            sidebar::Menu::Network => {
                let (align_x, padding) = match sidebar_pos {
                    sidebar::Position::Left => (Alignment::Start, padding::left(44).bottom(4)),
                    sidebar::Position::Right => (Alignment::End, padding::right(44).bottom(4)),
                };

                dashboard_modal(
                    self.network_editor
                        .view(&self.network)
                        .map(Message::NetworkEditor),
                    Message::Sidebar(screen::sidebar::Message::ToggleSidebarMenu(None)),
                    padding,
                    Alignment::End,
                    align_x,
                )
            }
        }
    }

    fn save_state_to_disk(&mut self, windows: &HashMap<window::Id, WindowSpec>) {
        if self.perf.is_soak() {
            // The demo workspace of a soak run must not replace the user's own.
            return;
        }
        // Alerts have their own file and their own write protection.
        self.intel.flush();

        if self.inhibit_saves {
            // Recovery without a verified backup: never overwrite the
            // original corrupt file (or a prior backup) with the blank
            // recovery workspace.
            log::error!(
                "Saving inhibited: corrupt saved state has no verified backup copy; \
                 the original saved-state file was left untouched."
            );
            self.notifications.push(Toast::error(
                "Saving inhibited: saved layout recovery has no verified backup copy.",
            ));
            return;
        }

        self.autosave.finish();
        match self.serialize_state(windows) {
            Ok(layout_str) => {
                let file_name = data::SAVED_STATE_PATH;
                if let Err(e) = data::write_json_to_file(&layout_str, file_name) {
                    log::error!("Failed to write layout state to file: {}", e);
                } else {
                    log::info!("Persisted state to {file_name}");
                    self.autosave.note_saved(layout_str);
                }
            }
            Err(e) => log::error!("Failed to serialize layout: {}", e),
        }

        if self.layout_manager.active_layout_id().is_some()
            && let Err(err) = self.active_dashboard_mut().save_paper_journal()
        {
            log::warn!("Paper journal save skipped: {err}");
        }

        self.sidebar.persist_metadata_cache();
    }

    fn serialize_state(
        &mut self,
        windows: &HashMap<window::Id, WindowSpec>,
    ) -> serde_json::Result<String> {
        self.active_dashboard_mut()
            .popout
            .iter_mut()
            .for_each(|(id, (_, window_spec))| {
                if let Some(new_window_spec) = windows.get(id) {
                    *window_spec = *new_window_spec;
                }
            });

        self.sidebar.sync_tickers_table_settings();

        let layouts = self.layout_manager.to_persisted();

        let main_window_spec = windows
            .iter()
            .find(|(id, _)| **id == self.main_window.id)
            .map(|(_, spec)| *spec);

        let audio_cfg = data::AudioStream::from(&self.audio_stream);

        let state = data::State::from_parts(
            layouts,
            self.theme.data_theme(),
            self.theme_editor.custom_theme.clone().map(data::Theme),
            main_window_spec,
            self.settings.timezone,
            self.sidebar.state.clone(),
            self.settings.scale_factor,
            audio_cfg,
            self.network.wanted().for_persistence(),
            *self.settings.volume_size_unit.wanted(),
            self.sidebar.cache_enabled(),
            *self.recording.settings(),
            *self.settings.boot.wanted(),
        );

        serde_json::to_string(&state)
    }
}
