use crate::connector::api::catalog;
use crate::modal::layout_manager::LayoutManager;
use crate::screen::dashboard::{Dashboard, pane};
use data::{
    UserTimezone,
    chart::kline::indicators::manifest::{
        self, Message as CatalogMessage, SourceAction, SourceChange, Trigger,
    },
    layout::{WindowSpec, pane::Axis, presets},
};

use iced::Task;
use iced::widget::pane_grid::{self, Configuration};
use std::vec;
use uuid::Uuid;

pub struct Layout {
    pub id: LayoutId,
    pub dashboard: Dashboard,
}

#[derive(Debug, Clone)]
pub struct LayoutId {
    pub unique: Uuid,
    pub name: String,
}

#[derive(Default)]
pub struct SharedChartResources {
    presets: presets::Library,
    indicator_catalog: manifest::State,
}

#[derive(Debug, Clone)]
pub enum ChartResourcesMessage {
    Presets(presets::Command),
    IndicatorCatalog(manifest::Message),
}

impl SharedChartResources {
    pub fn from_config(presets: Vec<data::chart::kline::ChartPreset>) -> Self {
        Self {
            presets: presets::Library::from_config(presets),
            indicator_catalog: manifest::State::default(),
        }
    }

    pub fn presets(&self) -> &presets::Library {
        &self.presets
    }

    pub fn indicator_catalog(&self) -> &manifest::State {
        &self.indicator_catalog
    }

    pub fn update(
        &mut self,
        message: CatalogMessage,
        api_http: &reqwest::Client,
    ) -> Task<CatalogMessage> {
        let fetch = |started: bool| {
            if started {
                Task::perform(catalog::fetch(api_http.clone()), CatalogMessage::Fetched)
            } else {
                Task::none()
            }
        };

        match message {
            CatalogMessage::Open => fetch(self.indicator_catalog.begin_load(Trigger::Open)),
            CatalogMessage::Refresh => fetch(self.indicator_catalog.begin_load(Trigger::Refresh)),
            CatalogMessage::ToggleSource(id) => match self.indicator_catalog.begin_toggle(&id) {
                Some(SourceAction::Remove(target)) => {
                    Task::perform(catalog::remove(target.clone()), move |result| {
                        CatalogMessage::SourceChanged {
                            id: target,
                            change: SourceChange::Removed,
                            result,
                        }
                    })
                }
                Some(SourceAction::Install { entry, base }) => {
                    let id = entry.id.clone();
                    Task::perform(
                        catalog::install(entry, base, api_http.clone()),
                        move |result| CatalogMessage::SourceChanged {
                            id,
                            change: SourceChange::Installed,
                            result,
                        },
                    )
                }
                None => Task::none(),
            },
            CatalogMessage::Fetched(result) => {
                match result {
                    Ok(fetched) => self.indicator_catalog.loaded(fetched),
                    Err(error) => self.indicator_catalog.failed(error),
                }
                Task::none()
            }
            CatalogMessage::SourceChanged { id, change, result } => {
                match result {
                    Ok(()) => self.indicator_catalog.operation_succeeded(id, change),
                    Err(error) => self.indicator_catalog.operation_failed(id, error),
                }
                Task::none()
            }
        }
    }

    pub fn update_presets(&mut self, command: presets::Command) -> Result<Option<Uuid>, String> {
        self.presets.update(command)
    }
}

/// How the saved state was found at startup. First boot (no saved-state
/// file) is the only origin that receives the Orderflow preset; restored
/// layouts are offered it as a new workspace instead of being overwritten,
/// and corrupt state is a recovery situation, never a first boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootOrigin {
    FirstBoot,
    Restored,
    RestoredEmpty,
    Corrupt {
        error: String,
        /// `Some` only when a byte-for-byte verified copy of the corrupt
        /// file exists at that path. `None` means no verified backup was
        /// made (unreadable source, failed copy, or a differing prior
        /// backup that must not be overwritten) — saving is then inhibited
        /// and no preservation claim may be made.
        backup_path: Option<std::path::PathBuf>,
        /// The workspace was restored from the last good copy instead of
        /// starting blank.
        rolled_back: bool,
    },
}

impl BootOrigin {
    #[cfg(test)]
    pub fn is_first_boot(&self) -> bool {
        matches!(self, Self::FirstBoot)
    }

    pub fn offers_new_workspace(&self) -> bool {
        matches!(self, Self::Restored | Self::RestoredEmpty)
    }

    /// True only for corrupt state with no verified backup copy: every
    /// save of the saved state must be inhibited so the original corrupt
    /// file (and any prior backup) stays untouched.
    pub fn saves_inhibited(&self) -> bool {
        matches!(
            self,
            Self::Corrupt {
                backup_path: None,
                ..
            }
        )
    }

    #[cfg(test)]
    pub fn can_save(&self) -> bool {
        !self.saves_inhibited()
    }

    pub fn recovery_error(&self) -> Option<String> {
        match self {
            Self::Corrupt {
                error,
                backup_path: Some(backup_path),
                rolled_back: true,
            } => Some(format!(
                "saved layout could not be loaded ({error}); a verified copy of the \
                 original saved-state file is preserved at {} — the workspace was \
                 rolled back to the last good copy",
                backup_path.display()
            )),
            Self::Corrupt {
                error,
                backup_path: None,
                rolled_back: true,
            } => Some(format!(
                "saved layout could not be loaded ({error}); no verified backup copy \
                 could be made — the original saved-state file at {} was left in \
                 place and any prior backup was not overwritten, so saving is \
                 inhibited until the original file is backed up manually; the \
                 workspace was rolled back to the last good copy",
                data::data_path(Some(data::SAVED_STATE_PATH)).display()
            )),
            Self::Corrupt {
                error,
                backup_path: Some(backup_path),
                ..
            } => Some(format!(
                "saved layout could not be loaded ({error}); a verified copy of the \
                 original saved-state file is preserved at {} — started with a blank \
                 recovery workspace instead of overwriting it with the Orderflow preset",
                backup_path.display()
            )),
            Self::Corrupt {
                error,
                backup_path: None,
                ..
            } => Some(format!(
                "saved layout could not be loaded ({error}); no verified backup copy \
                 could be made — the original saved-state file at {} was left in \
                 place and any prior backup was not overwritten, so saving is \
                 inhibited until the original file is backed up manually; started \
                 with a blank recovery workspace instead of the Orderflow preset",
                data::data_path(Some(data::SAVED_STATE_PATH)).display()
            )),
            _ => None,
        }
    }
}

pub struct SavedState {
    pub boot_origin: BootOrigin,
    pub layout_manager: LayoutManager,
    pub main_window: Option<WindowSpec>,
    pub scale_factor: data::ScaleFactor,
    pub timezone: data::UserTimezone,
    pub sidebar: data::Sidebar,
    pub theme: data::Theme,
    pub custom_theme: Option<data::Theme>,
    pub audio_cfg: data::AudioStream,
    pub volume_size_unit: exchange::SizeUnit,
    pub network: data::Network,
    pub cache_market_metadata: bool,
    pub recording: data::RecordingSettings,
}

impl SavedState {
    pub fn window(&self) -> (iced::window::Position, iced::Size) {
        let position = self.main_window.map(|w| w.position()).map_or(
            iced::window::Position::Centered,
            iced::window::Position::Specific,
        );
        let size = self
            .main_window
            .map_or_else(crate::window::default_size, |w| w.size());

        (position, size)
    }
}

impl Default for SavedState {
    fn default() -> Self {
        SavedState {
            boot_origin: BootOrigin::FirstBoot,
            layout_manager: LayoutManager::new(),
            main_window: None,
            scale_factor: data::ScaleFactor::default(),
            timezone: UserTimezone::default(),
            sidebar: data::Sidebar::default(),
            theme: data::Theme::default(),
            custom_theme: None,
            audio_cfg: data::AudioStream::default(),
            volume_size_unit: exchange::SizeUnit::default(),
            network: data::Network::default(),
            cache_market_metadata: false,
            recording: data::RecordingSettings::default(),
        }
    }
}

impl From<&Dashboard> for data::Dashboard {
    fn from(dashboard: &Dashboard) -> Self {
        use pane_grid::Node;

        fn from_layout(panes: &pane_grid::State<pane::State>, node: pane_grid::Node) -> data::Pane {
            match node {
                Node::Split {
                    axis, ratio, a, b, ..
                } => data::Pane::Split {
                    axis: match axis {
                        pane_grid::Axis::Horizontal => Axis::Horizontal,
                        pane_grid::Axis::Vertical => Axis::Vertical,
                    },
                    ratio,
                    a: Box::new(from_layout(panes, *a)),
                    b: Box::new(from_layout(panes, *b)),
                },
                Node::Pane(pane) => panes
                    .get(pane)
                    .map_or(data::Pane::default(), data::Pane::from),
            }
        }

        let main_window_layout = dashboard.panes.layout().clone();

        let popouts_layout: Vec<(data::Pane, WindowSpec)> = dashboard
            .popout
            .iter()
            .map(|(_, (pane, spec))| (from_layout(pane, pane.layout().clone()), *spec))
            .collect();

        data::Dashboard {
            version: data::layout::dashboard::DASHBOARD_LAYOUT_VERSION,
            pane: from_layout(&dashboard.panes, main_window_layout),
            popout: popouts_layout
                .iter()
                .map(|(pane, window_spec)| (pane.clone(), *window_spec))
                .collect(),
            chart_settings: dashboard.chart_settings,
        }
    }
}

impl From<&pane::State> for data::Pane {
    fn from(pane: &pane::State) -> Self {
        let streams = pane.streams.clone().into_waiting();
        let feed_source = pane.feed_source.into();

        match &pane.content {
            pane::Content::Starter => data::Pane::Starter {
                link_group: pane.link_group,
            },
            pane::Content::ShaderHeatmap(heatmap) => data::Pane::ShaderHeatmap {
                indicators: heatmap.indicator_config().clone(),
                stream_type: streams,
                settings: pane.settings.clone(),
                link_group: pane.link_group,
                feed_source,
            },
            pane::Content::Kline { chart, layout, .. } => data::Pane::KlineChart {
                layout: chart
                    .as_ref()
                    .map(|chart| Box::new(chart.serializable_config()))
                    .or_else(|| layout.clone()),
                stream_type: streams,
                settings: pane.settings.clone(),
                link_group: pane.link_group,
                feed_source,
            },
            pane::Content::TimeAndSales(_) => data::Pane::TimeAndSales {
                stream_type: streams,
                settings: pane.settings.clone(),
                link_group: pane.link_group,
                feed_source,
            },
            pane::Content::Ladder(_) => data::Pane::Ladder {
                stream_type: streams,
                settings: pane.settings.clone(),
                link_group: pane.link_group,
                feed_source,
            },
            pane::Content::Scanner(_) => data::Pane::Scanner {
                stream_type: streams,
                settings: pane.settings.clone(),
                link_group: pane.link_group,
                feed_source,
            },
        }
    }
}

pub fn configuration(pane: data::Pane) -> Configuration<pane::State> {
    use crate::screen::dashboard::demo::FeedSource;

    match pane {
        data::Pane::Split { axis, ratio, a, b } => Configuration::Split {
            axis: match axis {
                Axis::Horizontal => pane_grid::Axis::Horizontal,
                Axis::Vertical => pane_grid::Axis::Vertical,
            },
            ratio,
            a: Box::new(configuration(*a)),
            b: Box::new(configuration(*b)),
        },
        data::Pane::Starter { link_group } => Configuration::Pane(pane::State::from_config(
            pane::Content::Starter,
            vec![],
            data::layout::pane::Settings::default(),
            link_group,
            FeedSource::None,
        )),
        data::Pane::ShaderHeatmap {
            indicators,
            stream_type,
            settings,
            link_group,
            feed_source,
        } => {
            let content = pane::Content::ShaderHeatmap(pane::HeatmapContent::Parked(indicators));

            Configuration::Pane(pane::State::from_config(
                content,
                stream_type,
                settings,
                link_group,
                feed_source.into(),
            ))
        }
        data::Pane::KlineChart {
            layout,
            stream_type,
            settings,
            link_group,
            feed_source,
        } => {
            let content = pane::Content::Kline {
                chart: None,
                layout,
            };

            Configuration::Pane(pane::State::from_config(
                content,
                stream_type,
                settings,
                link_group,
                feed_source.into(),
            ))
        }
        data::Pane::TimeAndSales {
            stream_type,
            settings,
            link_group,
            feed_source,
        } => {
            let content = pane::Content::TimeAndSales(None);

            Configuration::Pane(pane::State::from_config(
                content,
                stream_type,
                settings,
                link_group,
                feed_source.into(),
            ))
        }
        data::Pane::Ladder {
            stream_type,
            settings,
            link_group,
            feed_source,
        } => {
            let content = pane::Content::Ladder(None);

            Configuration::Pane(pane::State::from_config(
                content,
                stream_type,
                settings,
                link_group,
                feed_source.into(),
            ))
        }
        data::Pane::Scanner {
            stream_type,
            settings,
            link_group,
            feed_source,
        } => {
            let content = pane::Content::Scanner(None);

            Configuration::Pane(pane::State::from_config(
                content,
                stream_type,
                settings,
                link_group,
                feed_source.into(),
            ))
        }
    }
}

fn corrupt_state(error: String) -> SavedState {
    // Preserve a verified copy of the saved layout for rollback/manual
    // restore. Only a byte-for-byte verified copy (see
    // `data::preserve_corrupt_saved_state`) may be reported as preserved;
    // on any failure the origin carries `backup_path: None`, which
    // inhibits all saves and makes no preservation claim.
    let (backup_path, error) = match data::preserve_corrupt_saved_state() {
        Ok(path) => (Some(path), error),
        Err(backup_error) => (None, format!("{error}; backup unverified: {backup_error}")),
    };

    let last_good = data::read_from_file(data::LAST_GOOD_STATE_PATH)
        .ok()
        .filter(|state| !state.layout_manager.layouts.is_empty());
    let rolled_back = last_good.is_some();
    let workspace = if rolled_back {
        "Rolling back to the last good copy"
    } else {
        "Starting with a blank recovery workspace"
    };

    match &backup_path {
        Some(path) => log::error!(
            "Saved layout could not be loaded ({error}). {workspace}; a verified \
             copy is preserved at {}.",
            path.display()
        ),
        None => log::error!(
            "Saved layout could not be loaded ({error}). {workspace}; no verified \
             backup copy exists, so saving is inhibited and the original file was \
             left in place."
        ),
    }

    let boot_origin = BootOrigin::Corrupt {
        error,
        backup_path,
        rolled_back,
    };

    match last_good {
        Some(state) => restore_state(state, boot_origin),
        None => SavedState {
            boot_origin,
            layout_manager: LayoutManager::recovery_blank(),
            ..SavedState::default()
        },
    }
}

pub fn load_saved_state() -> SavedState {
    // Probe first (non-destructively): a missing file is a first boot, a
    // present file is restored as-is, and anything unreadable is a recovery
    // situation — never a first boot.
    match data::probe_saved_state() {
        data::SavedStateProbe::Missing => SavedState::default(),
        data::SavedStateProbe::Corrupt(error) | data::SavedStateProbe::Unreadable(error) => {
            corrupt_state(error)
        }
        data::SavedStateProbe::Present => match data::read_from_file(data::SAVED_STATE_PATH) {
            Err(e) => corrupt_state(e.to_string()),
            Ok(state) => {
                data::store_last_good_saved_state();
                let boot_origin = if state.layout_manager.layouts.is_empty() {
                    BootOrigin::RestoredEmpty
                } else {
                    BootOrigin::Restored
                };
                restore_state(state, boot_origin)
            }
        },
    }
}

/// Build the runtime state from a parsed saved state.
fn restore_state(state: data::State, boot_origin: BootOrigin) -> SavedState {
    let mut de_layouts = vec![];

    for layout in &state.layout_manager.layouts {
        let mut popout_windows = Vec::new();

        for (pane, window_spec) in &layout.dashboard.popout {
            let configuration = configuration(pane.clone());
            popout_windows.push((configuration, *window_spec));
        }

        let layout_id = Uuid::new_v4();

        let dashboard = Dashboard::from_config(
            configuration(layout.dashboard.pane.clone()),
            popout_windows,
            layout.dashboard.chart_settings,
        );

        de_layouts.push((layout.name.clone(), layout_id, dashboard));
    }

    let layout_manager = {
        let mut layouts = Vec::with_capacity(de_layouts.len());

        for (name, layout_id, dashboard) in de_layouts {
            let id = LayoutId {
                unique: layout_id,
                name,
            };
            layouts.push(Layout { id, dashboard });
        }

        let restored_empty = layouts.is_empty();
        if restored_empty {
            log::error!("Saved state contained no layouts. Starting with a default layout.");
        }

        let active_layout = state
            .layout_manager
            .active_layout
            .as_ref()
            .and_then(|target_name| {
                layouts
                    .iter()
                    .find(|layout| layout.id.name == *target_name)
                    .map(|layout| layout.id.clone())
            });
        let mut layout_manager = LayoutManager::from_config(
            layouts,
            active_layout,
            state.layout_manager.chart_presets.clone(),
        );
        // Existing users keep their saved layout untouched and are
        // offered the Orderflow preset as a new workspace instead.
        layout_manager.set_offer_orderflow_preset(boot_origin.offers_new_workspace());
        layout_manager
    };

    // Hydrate secrets from keychain into the network config
    let mut network = state.network.clone();
    if network.server_auth_token.is_none()
        && let Some(ref url) = network.server_url
    {
        network.server_auth_token = data::config::auth::load_server_token(url);
    }
    exchange::unit::qty::set_preferred_currency(state.size_in_quote_ccy);
    crate::connector::fetcher::set_trade_fetch_mode(state.network.trade_fetch_mode.clone());

    if let Some(proxy) = network.proxy.as_mut()
        && proxy.auth().is_none()
        && let Some(auth) = data::config::auth::load_proxy_auth(proxy)
    {
        proxy.set_auth(Some(auth));
    }

    SavedState {
        boot_origin,
        theme: state.selected_theme,
        custom_theme: state.custom_theme,
        layout_manager,
        main_window: state.main_window,
        timezone: state.timezone,
        sidebar: state.sidebar,
        scale_factor: state.scale_factor,
        audio_cfg: state.audio_cfg,
        volume_size_unit: state.size_in_quote_ccy,
        network,
        cache_market_metadata: state.cache_market_metadata,
        recording: state.recording,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::dashboard::preset::{self, WorkspacePreset};
    use data::layout::pane::ContentKind;

    fn pane_kinds(dashboard: &Dashboard) -> Vec<ContentKind> {
        dashboard
            .panes
            .iter()
            .map(|(_, state)| state.content.kind())
            .collect()
    }

    fn serialize_saved_state(layout_manager: &LayoutManager) -> String {
        let state = data::State::from_parts(
            layout_manager.to_persisted(),
            data::Theme::default(),
            None,
            None,
            data::UserTimezone::default(),
            data::Sidebar::default(),
            data::ScaleFactor::default(),
            data::AudioStream::default(),
            data::Network::default(),
            exchange::SizeUnit::default(),
            false,
            data::RecordingSettings::default(),
            data::BootSettings::default(),
        );
        serde_json::to_string(&state).unwrap()
    }

    fn persist(layout_manager: &LayoutManager) {
        data::write_json_to_file(
            &serialize_saved_state(layout_manager),
            data::SAVED_STATE_PATH,
        )
        .unwrap();
    }

    #[test]
    fn blank_preset_retains_starter_panes_and_orderflow_has_none() {
        let blank = WorkspacePreset::Blank.dashboard();
        assert_eq!(pane_kinds(&blank), vec![ContentKind::Starter; 5]);
        assert!(!blank.is_orderflow_preset());

        let orderflow = WorkspacePreset::Orderflow.dashboard();
        assert_eq!(
            pane_kinds(&orderflow),
            vec![
                ContentKind::CandlestickChart,
                ContentKind::Ladder,
                ContentKind::TimeAndSales
            ]
        );
        assert!(orderflow.is_orderflow_preset());
        assert!(!pane_kinds(&orderflow).contains(&ContentKind::Starter));

        // Rollback switch: disabling the preset falls back to Blank.
        assert!(matches!(
            WorkspacePreset::first_boot_with_enabled(true),
            WorkspacePreset::Orderflow
        ));
        assert!(matches!(
            WorkspacePreset::first_boot_with_enabled(false),
            WorkspacePreset::Blank
        ));
        assert!(preset::orderflow_preset_enabled());
    }

    /// Production-path fixture: boot-settings read (as in `main`) followed by
    /// `load_saved_state`, against an isolated temporary data path only.
    ///
    /// The parent test never mutates this process's environment: it spawns
    /// this same test as a subprocess with `FLOWSURFACE_DATA_PATH` set via
    /// `Command::env`, so parallel tests cannot race on the variable and a
    /// panic cannot leak it. The child writes a completion marker that the
    /// parent verifies before cleaning the temporary directory.
    #[test]
    fn first_boot_restart_old_layout_and_corrupt_state_are_distinguished() {
        if std::env::var_os("FLOWSURFACE_M11_TEST_CHILD").is_some() {
            let dir = std::path::PathBuf::from(
                std::env::var_os("FLOWSURFACE_DATA_PATH")
                    .expect("child fixture requires FLOWSURFACE_DATA_PATH"),
            );
            first_boot_restart_old_layout_and_corrupt_body(&dir);
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "flowsurface-m11-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("layout::tests::first_boot_restart_old_layout_and_corrupt_state_are_distinguished")
            .arg("--nocapture")
            .env("FLOWSURFACE_DATA_PATH", &dir)
            .env("FLOWSURFACE_M11_TEST_CHILD", "1")
            .status()
            .expect("spawn child fixture test");
        let completed = dir.join("m11-fixture-complete").exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(status.success(), "child fixture test failed: {status}");
        assert!(
            completed,
            "child fixture did not run to completion (completion marker missing)"
        );
    }

    fn first_boot_restart_old_layout_and_corrupt_body(dir: &std::path::Path) {
        // First boot from an empty path: exactly the Orderflow preset.
        let _ = data::load_boot_settings();
        let first = load_saved_state();
        assert!(
            first.boot_origin.is_first_boot(),
            "empty path must be first boot, got {:?}",
            first.boot_origin
        );
        assert!(!first.boot_origin.offers_new_workspace());
        assert_eq!(first.layout_manager.layouts.len(), 1);
        assert_eq!(first.layout_manager.layouts[0].id.name, "Orderflow");
        let first_dashboard = &first.layout_manager.layouts[0].dashboard;
        assert_eq!(
            pane_kinds(first_dashboard),
            vec![
                ContentKind::CandlestickChart,
                ContentKind::Ladder,
                ContentKind::TimeAndSales
            ]
        );
        assert!(first_dashboard.is_orderflow_preset());

        // Persist like the app does on exit, then restart: restored unchanged.
        persist(&first.layout_manager);
        let _ = data::load_boot_settings();
        let restarted = load_saved_state();
        assert_eq!(restarted.boot_origin, BootOrigin::Restored);
        assert_eq!(restarted.layout_manager.layouts.len(), 1);
        assert_eq!(
            pane_kinds(&restarted.layout_manager.layouts[0].dashboard),
            vec![
                ContentKind::CandlestickChart,
                ContentKind::Ladder,
                ContentKind::TimeAndSales
            ]
        );
        assert!(
            restarted.layout_manager.layouts[0]
                .dashboard
                .is_orderflow_preset()
        );

        // Existing user: an old saved (Blank) layout opens unchanged, and
        // "Open as new workspace" adds Orderflow without touching it.
        let mut old_manager = {
            let layout_id = LayoutId {
                unique: Uuid::new_v4(),
                name: "Layout 1".to_string(),
            };
            let dashboard = Dashboard::blank();
            let state = data::State::from_parts(
                data::Layouts {
                    chart_presets: Vec::new(),
                    layouts: vec![data::Layout {
                        name: "Layout 1".to_string(),
                        dashboard: data::Dashboard::from(&dashboard),
                    }],
                    active_layout: Some("Layout 1".to_string()),
                },
                data::Theme::default(),
                None,
                None,
                data::UserTimezone::default(),
                data::Sidebar::default(),
                data::ScaleFactor::default(),
                data::AudioStream::default(),
                data::Network::default(),
                exchange::SizeUnit::default(),
                false,
                data::RecordingSettings::default(),
                data::BootSettings::default(),
            );
            data::write_json_to_file(
                &serde_json::to_string(&state).unwrap(),
                data::SAVED_STATE_PATH,
            )
            .unwrap();
            let _ = &layout_id;
            load_saved_state().layout_manager
        };
        assert_eq!(old_manager.layouts.len(), 1);
        assert_eq!(
            pane_kinds(&old_manager.layouts[0].dashboard),
            vec![ContentKind::Starter; 5]
        );
        let old_before =
            serde_json::to_string(&data::Dashboard::from(&old_manager.layouts[0].dashboard))
                .unwrap();

        let action =
            old_manager.update(crate::modal::layout_manager::Message::OpenOrderflowAsNewWorkspace);
        assert!(
            matches!(
                action,
                Some(crate::modal::layout_manager::Action::Select(_))
            ),
            "opening a new workspace must select it, got {action:?}"
        );
        assert_eq!(old_manager.layouts.len(), 2);
        let old_after =
            serde_json::to_string(&data::Dashboard::from(&old_manager.layouts[0].dashboard))
                .unwrap();
        assert_eq!(
            old_before, old_after,
            "saved layout must not be overwritten"
        );
        assert_eq!(old_manager.layouts[1].id.name, "Orderflow");
        assert!(old_manager.layouts[1].dashboard.is_orderflow_preset());

        // Opening again must not duplicate the Orderflow workspace.
        let again =
            old_manager.update(crate::modal::layout_manager::Message::OpenOrderflowAsNewWorkspace);
        assert!(again.is_none());
        assert_eq!(old_manager.layouts.len(), 2);

        // Corrupt state: recovery error, never mistaken for first boot, and
        // the corrupt bytes are preserved in a verified backup copy.
        let corrupt = "{ this is not saved state";
        std::fs::write(dir.join(data::SAVED_STATE_PATH), corrupt).unwrap();
        let _ = data::load_boot_settings();
        let recovered = load_saved_state();
        assert!(
            !recovered.boot_origin.is_first_boot(),
            "corrupt state must not be treated as first boot: {:?}",
            recovered.boot_origin
        );
        assert!(matches!(
            recovered.boot_origin,
            BootOrigin::Corrupt {
                backup_path: Some(_),
                ..
            }
        ));
        assert!(!recovered.boot_origin.saves_inhibited());
        assert!(recovered.boot_origin.can_save());
        let recovery = recovered
            .boot_origin
            .recovery_error()
            .expect("corrupt state must surface a recovery error");
        assert!(recovery.contains("saved-state_old"), "{recovery}");
        assert!(recovery.contains("verified copy"), "{recovery}");
        assert!(recovery.contains("preserved at"), "{recovery}");
        assert!(!recovered.boot_origin.offers_new_workspace());
        assert!(
            !recovered.layout_manager.layouts[0]
                .dashboard
                .is_orderflow_preset(),
            "corrupt state must not silently become the Orderflow preset"
        );
        let backup = std::fs::read_to_string(data::saved_state_backup_path()).unwrap();
        assert_eq!(backup, corrupt, "saved layout copy must be preserved");
        assert_eq!(
            std::fs::read_to_string(dir.join(data::SAVED_STATE_PATH)).unwrap(),
            corrupt,
            "verified backup must leave the original file in place"
        );

        // Second corruption with a differing prior backup: the prior
        // backup must not be overwritten, no preservation may be claimed
        // for the new corrupt file, and saving must be inhibited.
        let corrupt2 = "{ second corrupt saved state";
        std::fs::write(dir.join(data::SAVED_STATE_PATH), corrupt2).unwrap();
        let recovered2 = load_saved_state();
        assert!(matches!(
            recovered2.boot_origin,
            BootOrigin::Corrupt {
                backup_path: None,
                ..
            }
        ));
        assert!(recovered2.boot_origin.saves_inhibited());
        assert!(!recovered2.boot_origin.can_save());
        let recovery2 = recovered2
            .boot_origin
            .recovery_error()
            .expect("unbacked corrupt state must surface a recovery error");
        assert!(recovery2.contains("saving is inhibited"), "{recovery2}");
        assert!(recovery2.contains("not overwritten"), "{recovery2}");
        assert!(!recovery2.contains("is preserved at"), "{recovery2}");
        assert_eq!(
            std::fs::read_to_string(data::saved_state_backup_path()).unwrap(),
            corrupt,
            "prior backup must not be overwritten"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(data::SAVED_STATE_PATH)).unwrap(),
            corrupt2,
            "unbacked corrupt file must be left in place"
        );

        // Unreadable state (a directory where the file belongs): also a
        // recovery situation with no preservation claim and saves
        // inhibited — never a first boot.
        std::fs::remove_file(dir.join(data::SAVED_STATE_PATH)).unwrap();
        std::fs::create_dir(dir.join(data::SAVED_STATE_PATH)).unwrap();
        let recovered3 = load_saved_state();
        assert!(!recovered3.boot_origin.is_first_boot());
        assert!(matches!(
            recovered3.boot_origin,
            BootOrigin::Corrupt {
                backup_path: None,
                ..
            }
        ));
        assert!(recovered3.boot_origin.saves_inhibited());
        let recovery3 = recovered3
            .boot_origin
            .recovery_error()
            .expect("unreadable state must surface a recovery error");
        assert!(!recovery3.contains("is preserved at"), "{recovery3}");
        std::fs::remove_dir(dir.join(data::SAVED_STATE_PATH)).unwrap();

        // Completion marker for the parent (subprocess) test.
        std::fs::write(dir.join("m11-fixture-complete"), "ok").unwrap();
    }

    fn run_isolated_state_test(
        test_path: &str,
        child_env: &str,
        marker: &str,
        body: impl FnOnce(&std::path::Path),
    ) {
        if std::env::var_os(child_env).is_some() {
            let dir = std::path::PathBuf::from(
                std::env::var_os("FLOWSURFACE_DATA_PATH")
                    .expect("child fixture requires FLOWSURFACE_DATA_PATH"),
            );
            body(&dir);
            std::fs::write(dir.join(marker), "ok").unwrap();
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "flowsurface-{marker}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(test_path)
            .arg("--nocapture")
            .env("FLOWSURFACE_DATA_PATH", &dir)
            .env(child_env, "1")
            .status()
            .expect("spawn child fixture test");
        let completed = dir.join(marker).exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(status.success(), "child fixture test failed: {status}");
        assert!(
            completed,
            "child fixture did not run to completion (completion marker missing)"
        );
    }

    fn test_data_sources() -> crate::connector::client::DataSources {
        let client = reqwest::Client::new();
        crate::connector::client::DataSources {
            api_http: client.clone(),
            exchange: exchange::adapter::AdapterHandles::spawn_venues(
                &client,
                std::iter::empty::<exchange::adapter::Venue>(),
                None,
            ),
            server: None,
        }
    }

    #[test]
    fn restored_demo_workspace_stays_demo_and_opens_no_live_stream() {
        run_isolated_state_test(
            "layout::tests::restored_demo_workspace_stays_demo_and_opens_no_live_stream",
            "FLOWSURFACE_M13_DEMO_RESTORE_CHILD",
            "m13-demo-restore-complete",
            |_dir| {
                use crate::modal::layout_manager;
                use crate::screen::dashboard::demo::FeedSource;

                let mut manager = LayoutManager::new();
                let action = manager.update(layout_manager::Message::OpenDemoWorkspace);
                let Some(layout_manager::Action::Select(demo_uid)) = action else {
                    panic!("expected OpenDemoWorkspace to select DEMO layout, got {action:?}");
                };
                manager
                    .set_active_layout(demo_uid)
                    .expect("demo layout exists");
                assert_eq!(manager.demo_layout_id(), Some(demo_uid));

                let before_restore_ms = exchange::UnixMs::now().as_u64();
                persist(&manager);

                let _ = data::load_boot_settings();
                let mut restarted = load_saved_state();
                assert_eq!(restarted.boot_origin, BootOrigin::Restored);

                let restored_demo_id = restarted
                    .layout_manager
                    .demo_layout_id()
                    .expect("demo_layout_id must find restored Demo (Offline) layout");
                let restored_demo_layout = restarted
                    .layout_manager
                    .get_mut(restored_demo_id)
                    .expect("restored demo layout exists");
                assert_eq!(restored_demo_layout.id.name, "Demo (Offline)");

                let main = iced::window::Id::unique();
                let ds = test_data_sources();

                let verify_demo_dashboard = |dash: &Dashboard| {
                    assert!(dash.is_demo_active());
                    assert!(
                        dash.streams.combined_used().next().is_none(),
                        "demo panes must produce no live stream in dashboard subscription set"
                    );
                    assert!(!dash.satisfies_public_feed_acceptance(main));
                    assert!(dash.demo.anchor_ms() >= before_restore_ms);

                    let summary = dash.status_row_summary(main);
                    assert_eq!(summary.feed_source, FeedSource::Demo);
                    assert!(summary.source.contains("DEMO"));
                    assert!(!summary.source.to_ascii_uppercase().contains("LIVE"));

                    let mut saw_chart = false;
                    let mut saw_ladder = false;
                    let mut saw_tape = false;
                    let mut saw_scanner = false;
                    for (_pane, state) in dash.panes.iter() {
                        assert_eq!(state.feed_source(), FeedSource::Demo);
                        assert_eq!(state.source_badge_label(), Some("DEMO"));
                        assert!(!state.feed_source().is_live_mode());
                        assert!(!state.feed_source().uses_live_transport());

                        let snap = state.ui_snapshot();
                        match snap.content_kind {
                            ContentKind::CandlestickChart => {
                                let chart = snap.chart.as_ref().expect("restored demo chart");
                                assert!(chart.bar_count > 0);
                                assert!(chart.raw_trade_count > 0);
                                saw_chart = true;
                            }
                            ContentKind::Ladder => {
                                let ladder = snap.ladder.as_ref().expect("restored demo ladder");
                                assert!(!ladder.bids.is_empty() && !ladder.asks.is_empty());
                                assert!(!ladder.trade_bins.is_empty());
                                saw_ladder = true;
                            }
                            ContentKind::TimeAndSales => {
                                let tape = snap.tape.as_ref().expect("restored demo tape");
                                assert!(!tape.rows.is_empty());
                                saw_tape = true;
                            }
                            ContentKind::Scanner => {
                                // PaneUiSnapshot carries no scanner field, so
                                // read the pane content directly; the DEMO
                                // badge for this pane is already asserted
                                // above the match via source_badge_label().
                                let pane::Content::Scanner(Some(panel)) = &state.content else {
                                    panic!("restored demo scanner pane must be initialized");
                                };
                                // Restoring anchors the demo at the current time, and
                                // not every time of day has an order block.
                                assert!(
                                    panel.is_seeded(
                                        crate::screen::dashboard::demo::demo_ticker(),
                                        exchange::Timeframe::M5,
                                    ),
                                    "restored demo scanner must be seeded with klines"
                                );
                                saw_scanner = true;
                            }
                            other => panic!("unexpected pane kind in DEMO layout: {other:?}"),
                        }
                    }
                    assert!(saw_chart && saw_ladder && saw_tape && saw_scanner);
                };

                verify_demo_dashboard(&restored_demo_layout.dashboard);

                // Ticking must keep every pane Demo and must never admit live transport.
                let _ = restored_demo_layout
                    .dashboard
                    .tick(std::time::Instant::now(), &ds, main);
                verify_demo_dashboard(&restored_demo_layout.dashboard);

                // Clone path (src/main.rs Action::Clone) must also stay Demo with no live streams.
                let ser_dashboard = data::Dashboard::from(&restored_demo_layout.dashboard);
                let popout_windows = ser_dashboard
                    .popout
                    .iter()
                    .map(|(pane, spec)| (configuration(pane.clone()), *spec))
                    .collect();
                let cloned = Dashboard::from_config(
                    configuration(ser_dashboard.pane),
                    popout_windows,
                    ser_dashboard.chart_settings,
                );
                verify_demo_dashboard(&cloned);
            },
        );
    }

    #[test]
    fn restored_live_workspace_restores_as_live_unconnected() {
        run_isolated_state_test(
            "layout::tests::restored_live_workspace_restores_as_live_unconnected",
            "FLOWSURFACE_M13_LIVE_RESTORE_CHILD",
            "m13-live-restore-complete",
            |_dir| {
                use crate::screen::dashboard::demo::FeedSource;

                let mut dash = Dashboard::orderflow();
                let ticker = exchange::supported_public_instruments()[0];
                let pane_kinds: Vec<_> = dash
                    .panes
                    .iter()
                    .map(|(pane_id, state)| (*pane_id, state.content.kind()))
                    .collect();
                for (pane_id, kind) in pane_kinds {
                    dash.panes
                        .get_mut(pane_id)
                        .unwrap()
                        .set_content_and_streams_for_source(
                            vec![ticker],
                            kind,
                            1,
                            FeedSource::Live { connected: true },
                        );
                }

                let layout_id = LayoutId {
                    unique: Uuid::new_v4(),
                    name: "Live Layout".to_string(),
                };
                let manager = LayoutManager::from_config(
                    vec![Layout {
                        id: layout_id.clone(),
                        dashboard: dash,
                    }],
                    Some(layout_id),
                    Vec::new(),
                );
                persist(&manager);

                let _ = data::load_boot_settings();
                let mut restarted = load_saved_state();
                assert_eq!(restarted.boot_origin, BootOrigin::Restored);
                assert!(restarted.layout_manager.demo_layout_id().is_none());

                let restored = &mut restarted.layout_manager.layouts[0].dashboard;
                assert!(!restored.is_demo_active());
                for (_, state) in restored.panes.iter() {
                    assert_eq!(state.feed_source(), FeedSource::Live { connected: false });
                    assert_eq!(state.source_badge_label(), Some("DISCONNECTED"));
                    assert!(!state.feed_source().is_demo());
                }

                // Resolve streams & tick: must remain Live { connected: false } and enter live transport.
                let main = iced::window::Id::unique();
                let ds = test_data_sources();
                let (pane_uuid, resolved_streams) = {
                    let (_, state) = restored.panes.iter().next().unwrap();
                    let waiting = state.streams.waiting_streams().unwrap().to_vec();
                    let resolved = waiting
                        .into_iter()
                        .flat_map(|p| p.into_stream_kinds(|_| Some(ticker)).unwrap())
                        .collect::<Vec<_>>();
                    (state.unique_id(), resolved)
                };
                let _ = restored.resolve_streams(main, pane_uuid, resolved_streams);
                let _ = restored.tick(std::time::Instant::now(), &ds, main);
                assert!(restored.streams.combined_used().next().is_some());
                for (_, state) in restored.panes.iter() {
                    assert_eq!(state.feed_source(), FeedSource::Live { connected: false });
                }
            },
        );
    }

    #[test]
    fn old_layout_without_feed_source_restores_as_live() {
        run_isolated_state_test(
            "layout::tests::old_layout_without_feed_source_restores_as_live",
            "FLOWSURFACE_M13_LEGACY_RESTORE_CHILD",
            "m13-legacy-restore-complete",
            |dir| {
                use crate::screen::dashboard::demo::FeedSource;

                let legacy_json = r#"{
  "layout_manager": {
    "layouts": [
      {
        "name": "Legacy Layout",
        "dashboard": {
          "pane": {
            "Split": {
              "axis": "Vertical",
              "ratio": 0.5,
              "a": {
                "KlineChart": {
                  "layout": null,
                  "stream_type": [
                    {
                      "Kline": {
                        "ticker": "BinanceLinear:BTCUSDT",
                        "timeframe": "M5"
                      }
                    }
                  ],
                  "settings": {},
                  "link_group": null
                }
              },
              "b": {
                "Split": {
                  "axis": "Horizontal",
                  "ratio": 0.5,
                  "a": {
                    "Ladder": {
                      "stream_type": [
                        {
                          "Trades": {
                            "ticker": "BinanceLinear:BTCUSDT"
                          }
                        }
                      ],
                      "settings": {},
                      "link_group": null
                    }
                  },
                  "b": {
                    "Split": {
                      "axis": "Horizontal",
                      "ratio": 0.5,
                      "a": {
                        "TimeAndSales": {
                          "stream_type": [
                            {
                              "Trades": {
                                "ticker": "BinanceLinear:BTCUSDT"
                              }
                            }
                          ],
                          "settings": {},
                          "link_group": null
                        }
                      },
                      "b": {
                        "Split": {
                          "axis": "Vertical",
                          "ratio": 0.5,
                          "a": {
                            "ShaderHeatmap": {
                              "indicators": {
                                "volume": {
                                  "enabled": true
                                }
                              },
                              "stream_type": [],
                              "settings": {},
                              "link_group": null
                            }
                          },
                          "b": {
                            "Starter": {
                              "link_group": null
                            }
                          }
                        }
                      }
                    }
                  }
                }
              }
            }
          },
          "popout": []
        }
      }
    ],
    "active_layout": "Legacy Layout"
  }
}"#;
                std::fs::write(dir.join(data::SAVED_STATE_PATH), legacy_json).unwrap();

                let raw_state: data::State =
                    serde_json::from_str(legacy_json).expect("legacy json deserializes");
                assert_eq!(raw_state.version, 1);
                assert_eq!(raw_state.layout_manager.layouts[0].dashboard.version, 1);

                let _ = data::load_boot_settings();
                let restarted = load_saved_state();
                assert_eq!(restarted.boot_origin, BootOrigin::Restored);
                assert!(restarted.layout_manager.demo_layout_id().is_none());

                let dash = &restarted.layout_manager.layouts[0].dashboard;
                assert!(!dash.is_demo_active());

                let mut non_starter_count = 0usize;
                let mut starter_count = 0usize;
                for (_, state) in dash.panes.iter() {
                    if state.content.kind() == ContentKind::Starter {
                        assert_eq!(state.feed_source(), FeedSource::None);
                        starter_count += 1;
                    } else {
                        assert_eq!(
                            state.feed_source(),
                            FeedSource::Live { connected: false },
                            "legacy pane {:?} without feed_source must restore as Live{{connected:false}}",
                            state.content.kind()
                        );
                        non_starter_count += 1;
                    }
                }
                assert_eq!(non_starter_count, 4);
                assert_eq!(starter_count, 1);
            },
        );
    }

    fn collect_json_pane_feed_sources(
        pane: &serde_json::Value,
        out: &mut Vec<(String, Option<String>)>,
    ) {
        let Some(obj) = pane.as_object() else {
            panic!("expected pane JSON object, got {pane}");
        };
        if let Some(split) = obj.get("Split").and_then(|v| v.as_object()) {
            collect_json_pane_feed_sources(&split["a"], out);
            collect_json_pane_feed_sources(&split["b"], out);
            return;
        }
        for (variant, body) in obj {
            let source = body
                .get("feed_source")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            out.push((variant.clone(), source));
        }
    }

    #[test]
    fn saved_state_json_records_demo_feed_source() {
        use crate::modal::layout_manager;
        use crate::screen::dashboard::demo::FeedSource;

        let mut manager = LayoutManager::new();
        // Put a live pane in a separate layout so the JSON contains both LIVE and DEMO
        // panes, and rename the demo layout so DEMO cannot be inferred from the name.
        let mut live_dash = Dashboard::orderflow();
        let ticker = exchange::supported_public_instruments()[0];
        let live_pane_id = live_dash.panes.iter().next().map(|(p, _)| *p).unwrap();
        live_dash
            .panes
            .get_mut(live_pane_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![ticker],
                ContentKind::CandlestickChart,
                1,
                FeedSource::Live { connected: true },
            );
        let live_uid = Uuid::new_v4();
        manager.insert_layout(
            LayoutId {
                unique: live_uid,
                name: "Live Workspace".to_string(),
            },
            live_dash,
        );

        let action = manager.update(layout_manager::Message::OpenDemoWorkspace);
        let Some(layout_manager::Action::Select(demo_uid)) = action else {
            panic!("expected OpenDemoWorkspace to select DEMO layout, got {action:?}");
        };
        manager
            .set_active_layout(demo_uid)
            .expect("demo layout exists");
        manager.get_mut(demo_uid).unwrap().id.name = "Neutral Name".to_string();

        let json_str = serialize_saved_state(&manager);
        let root: serde_json::Value =
            serde_json::from_str(&json_str).expect("saved state JSON parses");

        assert_eq!(
            root["version"].as_u64(),
            Some(data::config::state::SAVED_STATE_VERSION as u64)
        );
        let layouts = root["layout_manager"]["layouts"]
            .as_array()
            .expect("layouts array");

        let live_layout = layouts
            .iter()
            .find(|l| l["name"] == "Live Workspace")
            .expect("live layout serialized");
        assert_eq!(
            live_layout["dashboard"]["version"].as_u64(),
            Some(data::layout::dashboard::DASHBOARD_LAYOUT_VERSION as u64)
        );
        let mut live_sources = Vec::new();
        collect_json_pane_feed_sources(&live_layout["dashboard"]["pane"], &mut live_sources);
        assert_eq!(
            live_sources,
            vec![
                ("KlineChart".to_string(), Some("Live".to_string())),
                ("Ladder".to_string(), Some("None".to_string())),
                ("TimeAndSales".to_string(), Some("None".to_string())),
            ]
        );

        let demo_layout = layouts
            .iter()
            .find(|l| l["name"] == "Neutral Name")
            .expect("demo layout serialized");
        assert_eq!(
            demo_layout["dashboard"]["version"].as_u64(),
            Some(data::layout::dashboard::DASHBOARD_LAYOUT_VERSION as u64)
        );
        let mut demo_sources = Vec::new();
        collect_json_pane_feed_sources(&demo_layout["dashboard"]["pane"], &mut demo_sources);
        assert_eq!(demo_sources.len(), 4);
        assert_eq!(
            demo_sources[3],
            ("Scanner".to_string(), Some("Demo".to_string())),
            "4th DEMO pane must be the Scanner pane carrying feed_source=Demo"
        );
        for (variant, source) in &demo_sources {
            assert_eq!(
                source.as_deref(),
                Some("Demo"),
                "pane {variant} must explicitly carry feed_source=Demo in saved-state.json"
            );
        }
    }

    #[test]
    fn restored_runtime_dashboard_from_saved_state_is_demo() {
        run_isolated_state_test(
            "layout::tests::restored_runtime_dashboard_from_saved_state_is_demo",
            "FLOWSURFACE_M13_RUNTIME_DEMO_RESTORE_CHILD",
            "m13-runtime-demo-restore-complete",
            |_dir| {
                use crate::modal::layout_manager;
                use crate::screen::dashboard::demo::FeedSource;

                let mut manager = LayoutManager::new();
                let action = manager.update(layout_manager::Message::OpenDemoWorkspace);
                let Some(layout_manager::Action::Select(demo_uid)) = action else {
                    panic!("expected OpenDemoWorkspace to select DEMO layout, got {action:?}");
                };
                manager
                    .set_active_layout(demo_uid)
                    .expect("demo layout exists");
                // Rename to verify restoration uses persisted feed_source, not layout name.
                manager.get_mut(demo_uid).unwrap().id.name = "Custom Workspace".to_string();

                let before_restore_ms = exchange::UnixMs::now().as_u64();
                persist(&manager);

                // Startup conversion path: load_saved_state -> select active layout -> Dashboard::load_layout
                let _ = data::load_boot_settings();
                let mut restarted = load_saved_state();
                assert_eq!(restarted.boot_origin, BootOrigin::Restored);

                let active_uid = restarted
                    .layout_manager
                    .active_layout_id()
                    .expect("active layout present")
                    .unique;
                assert_eq!(restarted.layout_manager.demo_layout_id(), Some(active_uid));

                let main = iced::window::Id::unique();
                restarted
                    .layout_manager
                    .set_active_layout(active_uid)
                    .expect("set active layout");
                restarted
                    .layout_manager
                    .park_inactive_layouts(active_uid, main);
                let dash = &mut restarted
                    .layout_manager
                    .get_mut(active_uid)
                    .expect("active layout exists")
                    .dashboard;
                let _ = dash.load_layout(main);

                assert!(dash.is_demo_active());
                assert!(
                    dash.demo.anchor_ms() >= before_restore_ms,
                    "restored demo pipeline must be freshly anchored"
                );
                assert!(
                    dash.streams.combined_used().next().is_none(),
                    "demo panes must create zero live streams"
                );

                for (_, state) in dash.panes.iter() {
                    assert_eq!(state.feed_source(), FeedSource::Demo);
                    assert!(!state.feed_source().is_live_mode());
                    assert!(!state.feed_source().uses_live_transport());
                }

                let summary = dash.status_row_summary(main);
                assert_eq!(summary.feed_source, FeedSource::Demo);
                assert!(
                    summary.source.contains("DEMO"),
                    "expected workspace source to contain DEMO, got {:?}",
                    summary.source
                );
                assert!(!summary.source.to_ascii_uppercase().contains("LIVE"));

                let ds = test_data_sources();
                let _ = dash.tick(std::time::Instant::now(), &ds, main);
                assert!(dash.streams.combined_used().next().is_none());
                for (_, state) in dash.panes.iter() {
                    assert_eq!(state.feed_source(), FeedSource::Demo);
                }
            },
        );
    }

    #[test]
    fn old_saved_state_without_feed_source_restores_live_unconnected() {
        run_isolated_state_test(
            "layout::tests::old_saved_state_without_feed_source_restores_live_unconnected",
            "FLOWSURFACE_M13_OLD_SAVED_STATE_CHILD",
            "m13-old-saved-state-complete",
            |dir| {
                use crate::screen::dashboard::demo::FeedSource;

                // Even if an old saved-state.json has a layout named "Demo (Offline)",
                // omitting feed_source must restore every non-starter pane as Live { connected: false }.
                let old_json = r#"{
  "layout_manager": {
    "layouts": [
      {
        "name": "Demo (Offline)",
        "dashboard": {
          "pane": {
            "Split": {
              "axis": "Vertical",
              "ratio": 0.65,
              "a": {
                "KlineChart": {
                  "layout": null,
                  "stream_type": [
                    {
                      "Kline": {
                        "ticker": "BinanceLinear:BTCUSDT",
                        "timeframe": "M5"
                      }
                    }
                  ],
                  "settings": {},
                  "link_group": null
                }
              },
              "b": {
                "Split": {
                  "axis": "Horizontal",
                  "ratio": 0.5,
                  "a": {
                    "Ladder": {
                      "stream_type": [
                        {
                          "Trades": {
                            "ticker": "BinanceLinear:BTCUSDT"
                          }
                        }
                      ],
                      "settings": {},
                      "link_group": null
                    }
                  },
                  "b": {
                    "TimeAndSales": {
                      "stream_type": [
                        {
                          "Trades": {
                            "ticker": "BinanceLinear:BTCUSDT"
                          }
                        }
                      ],
                      "settings": {},
                      "link_group": null
                    }
                  }
                }
              }
            }
          },
          "popout": []
        }
      }
    ],
    "active_layout": "Demo (Offline)"
  }
}"#;
                std::fs::write(dir.join(data::SAVED_STATE_PATH), old_json).unwrap();

                let _ = data::load_boot_settings();
                let mut restarted = load_saved_state();
                assert_eq!(restarted.boot_origin, BootOrigin::Restored);
                assert!(restarted.layout_manager.demo_layout_id().is_none());

                let main = iced::window::Id::unique();
                let dash = &mut restarted.layout_manager.layouts[0].dashboard;
                let _ = dash.load_layout(main);
                assert!(!dash.is_demo_active());
                assert_eq!(dash.panes.len(), 3);

                for (_, state) in dash.panes.iter() {
                    assert_eq!(state.feed_source(), FeedSource::Live { connected: false });
                    assert!(!state.feed_source().is_demo());
                    assert_eq!(state.source_badge_label(), Some("DISCONNECTED"));
                }

                let summary = dash.status_row_summary(main);
                assert_eq!(summary.feed_source, FeedSource::Live { connected: false });
                assert!(summary.source.contains("LIVE (DISCONNECTED)"));
                assert!(!summary.source.contains("DEMO"));
            },
        );
    }

    const ROLLBACK_LAYOUT: &str = "Rollback Workspace";

    /// Saved-state text with a trailing newline, so that a re-serialised copy
    /// would differ from the source.
    fn good_state_text() -> String {
        let id = LayoutId {
            unique: Uuid::new_v4(),
            name: ROLLBACK_LAYOUT.to_string(),
        };
        let manager = LayoutManager::from_config(
            vec![Layout {
                id: id.clone(),
                dashboard: Dashboard::orderflow(),
            }],
            Some(id),
            Vec::new(),
        );
        format!("{}\n", serialize_saved_state(&manager))
    }

    fn assert_rolled_back(restored: &SavedState) {
        assert!(matches!(
            restored.boot_origin,
            BootOrigin::Corrupt {
                rolled_back: true,
                ..
            }
        ));
        assert_eq!(restored.layout_manager.layouts.len(), 1);
        assert_eq!(restored.layout_manager.layouts[0].id.name, ROLLBACK_LAYOUT);
        assert!(!restored.boot_origin.offers_new_workspace());
        let message = restored.boot_origin.recovery_error().unwrap();
        assert!(
            message.contains("rolled back to the last good copy"),
            "{message}"
        );
    }

    /// Boot once from a good state, replace it with `corrupt`, boot again.
    fn boot_good_then(dir: &std::path::Path, corrupt: &str) -> SavedState {
        let good = good_state_text();
        std::fs::write(dir.join(data::SAVED_STATE_PATH), &good).unwrap();
        assert_eq!(load_saved_state().boot_origin, BootOrigin::Restored);
        std::fs::write(dir.join(data::SAVED_STATE_PATH), corrupt).unwrap();
        let restored = load_saved_state();
        assert_eq!(
            std::fs::read_to_string(dir.join(data::LAST_GOOD_STATE_PATH)).unwrap(),
            good,
            "a corrupt file must not refresh the last good copy"
        );
        restored
    }

    #[test]
    fn normal_boot_stores_identical_last_good_copy() {
        run_isolated_state_test(
            "layout::tests::normal_boot_stores_identical_last_good_copy",
            "FLOWSURFACE_LAST_GOOD_COPY_CHILD",
            "last-good-copy-complete",
            |dir| {
                let good = good_state_text();
                std::fs::write(dir.join(data::SAVED_STATE_PATH), &good).unwrap();
                let _ = load_saved_state();
                let last_good = dir.join(data::LAST_GOOD_STATE_PATH);
                assert_eq!(std::fs::read_to_string(&last_good).unwrap(), good);

                // A state without layouts must not replace the copy.
                std::fs::write(dir.join(data::SAVED_STATE_PATH), "{}").unwrap();
                assert_eq!(load_saved_state().boot_origin, BootOrigin::RestoredEmpty);
                assert_eq!(std::fs::read_to_string(&last_good).unwrap(), good);
            },
        );
    }

    #[test]
    fn corrupt_state_rolls_back_to_last_good() {
        run_isolated_state_test(
            "layout::tests::corrupt_state_rolls_back_to_last_good",
            "FLOWSURFACE_ROLLBACK_CHILD",
            "rollback-complete",
            |dir| {
                let corrupt = "{ this is not saved state";
                let restored = boot_good_then(dir, corrupt);
                assert_rolled_back(&restored);
                assert!(restored.boot_origin.can_save());
                assert_eq!(
                    std::fs::read_to_string(data::saved_state_backup_path()).unwrap(),
                    corrupt
                );
            },
        );
    }

    #[test]
    fn truncated_state_rolls_back_to_last_good() {
        run_isolated_state_test(
            "layout::tests::truncated_state_rolls_back_to_last_good",
            "FLOWSURFACE_TRUNCATED_ROLLBACK_CHILD",
            "truncated-rollback-complete",
            |dir| {
                let good =
                    good_state_text().replace("\"antialiasing\":true", "\"antialiasing\":false");
                let restored = boot_good_then(dir, &good[..good.len() / 2]);
                assert_rolled_back(&restored);

                std::fs::write(dir.join(data::LAST_GOOD_STATE_PATH), &good).unwrap();
                assert!(!data::load_boot_settings().antialiasing);
            },
        );
    }

    #[test]
    fn corrupt_last_good_gives_blank_recovery() {
        run_isolated_state_test(
            "layout::tests::corrupt_last_good_gives_blank_recovery",
            "FLOWSURFACE_CORRUPT_LAST_GOOD_CHILD",
            "corrupt-last-good-complete",
            |dir| {
                std::fs::write(dir.join(data::SAVED_STATE_PATH), "{ corrupt").unwrap();
                std::fs::write(dir.join(data::LAST_GOOD_STATE_PATH), "{ also").unwrap();
                let restored = load_saved_state();
                assert!(matches!(
                    restored.boot_origin,
                    BootOrigin::Corrupt {
                        backup_path: Some(_),
                        rolled_back: false,
                        ..
                    }
                ));
                assert_eq!(
                    pane_kinds(&restored.layout_manager.layouts[0].dashboard),
                    vec![ContentKind::Starter; 5]
                );
                let message = restored.boot_origin.recovery_error().unwrap();
                assert!(message.contains("blank recovery workspace"), "{message}");
            },
        );
    }

    #[test]
    fn unverified_backup_inhibits_saves_even_when_rolled_back() {
        run_isolated_state_test(
            "layout::tests::unverified_backup_inhibits_saves_even_when_rolled_back",
            "FLOWSURFACE_UNBACKED_ROLLBACK_CHILD",
            "unbacked-rollback-complete",
            |dir| {
                std::fs::write(data::saved_state_backup_path(), "prior backup").unwrap();
                let restored = boot_good_then(dir, "{ corrupt");
                assert_rolled_back(&restored);
                assert!(restored.boot_origin.saves_inhibited());
                assert_eq!(
                    std::fs::read_to_string(data::saved_state_backup_path()).unwrap(),
                    "prior backup"
                );
            },
        );
    }
}
