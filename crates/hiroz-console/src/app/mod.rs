//! TUI Application module
//!
//! This module contains the App struct and all TUI-related functionality,
//! split into submodules:
//! - `state`: Types, enums, and constants
//! - `render`: UI rendering methods
//! - `input`: Filter and input handling

pub mod input;
pub mod monitor;
pub mod plugins;
pub mod recorder;
pub mod render;
pub mod state;

use std::{
    collections::HashMap,
    fs,
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use ratatui::widgets::{ListState, ScrollbarState};
use tokio::sync::watch;

use crate::core::echo::{EchoState, run_echo_worker};
use crate::core::engine::CoreEngine;
use monitor::TopicMonitor;
use plugins::PluginManager;
use recorder::Recorder;

pub use state::*;

pub struct App {
    pub core: Arc<CoreEngine>,

    // Core dependencies
    pub connection_status: ConnectionStatus,
    pub config: Config,
    pub recorder: Recorder,

    // Panel state
    pub current_panel: Panel,
    pub selected_index: usize,
    /// Remembers each panel's selected index so returning to a panel restores
    /// its position instead of jumping back to the top.
    pub panel_selected: HashMap<Panel, usize>,
    /// Scroll/selection state for the main list widget (drives viewport scrolling)
    pub list_state: ListState,

    // Focus state
    pub focus_pane: FocusPane,
    pub detail_state: DetailState,

    // Cached graph data for rendering (to reduce lock contention)
    pub cached_topics: Vec<(String, String)>, // (topic_name, type_name)
    pub cached_nodes: Vec<(String, String)>,  // (node_name, namespace)
    pub cached_services: Vec<(String, String)>, // (service_name, type_name)

    pub cache_timestamp: std::time::Instant,

    // Status
    pub status_message: String,
    pub status_message_time: Option<Instant>,
    pub spinner_frame: usize,

    // Screenshot
    pub take_screenshot: bool,

    // Help
    pub show_help: bool,

    // Detail scrolling
    pub detail_scroll: usize,
    pub detail_scroll_state: ScrollbarState,

    // Filter state
    pub filter_mode: bool,
    pub filter_input: String,
    pub filter_cursor: usize,

    // Multi-topic measurement
    pub monitor: TopicMonitor,
    pub measure_selected_index: usize,

    // WASM plugin state
    pub plugin_mgr: PluginManager,

    // Live message echo: one buffer per measured topic, all collected in the
    // background so switching the selected topic just changes which is shown.
    pub echo_states: Arc<Mutex<HashMap<String, EchoState>>>,
    echo_tx: watch::Sender<Vec<String>>,
    /// Last topic set pushed to the echo worker, to avoid redundant notifications.
    last_echo_topics: Vec<String>,
    /// Last selected echo topic, to reset scroll only when the selection moves.
    last_selected_echo_topic: Option<String>,
    /// Top visible line of the echo scrollback (clamped during render).
    pub echo_scroll: usize,
    /// When true, the echo view stays pinned to the newest line (tail).
    pub echo_follow: bool,
    /// Visible height of the echo pane, set during render for paging math.
    pub echo_viewport: usize,
}

impl App {
    pub async fn new(
        core: Arc<CoreEngine>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let recorder = Recorder::open("hiroz-metrics.db")?;

        // Load configuration
        let config = Self::load_config();

        let monitor = TopicMonitor::new(
            core.session.clone(),
            core.domain_id,
            core.backend,
            Duration::from_secs(config.rate_cache_ttl_seconds),
        );

        // Spawn the background echo worker that keeps a per-topic buffer for
        // every measured topic, collected continuously regardless of selection.
        let echo_states = Arc::new(Mutex::new(HashMap::new()));
        let (echo_tx, echo_rx) = watch::channel(Vec::new());
        tokio::spawn(run_echo_worker(core.clone(), echo_states.clone(), echo_rx));

        Ok(Self {
            core: core.clone(),
            connection_status: ConnectionStatus::Connected,
            config: config.clone(),
            recorder,
            current_panel: Panel::Topics,
            selected_index: 0,
            panel_selected: HashMap::new(),
            list_state: ListState::default(),
            focus_pane: FocusPane::List,
            detail_state: DetailState::default(),
            cached_topics: Vec::new(),
            cached_nodes: Vec::new(),
            cached_services: Vec::new(),
            cache_timestamp: std::time::Instant::now(),
            status_message: DEFAULT_STATUS_MESSAGE.to_string(),
            status_message_time: None,
            spinner_frame: 0,
            take_screenshot: false,
            show_help: false,
            detail_scroll: 0,
            detail_scroll_state: ScrollbarState::default(),
            filter_mode: false,
            filter_input: String::new(),
            filter_cursor: 0,
            monitor,
            measure_selected_index: 0,
            plugin_mgr: PluginManager::new(),
            echo_states,
            echo_tx,
            last_echo_topics: Vec::new(),
            last_selected_echo_topic: None,
            echo_scroll: 0,
            echo_follow: true,
            echo_viewport: 0,
        })
    }

    /// Keep the echo worker's subscriber set in sync with the measured topics
    /// (collected continuously in the background), and reset the echo view to the
    /// tail whenever the *selected* topic changes. Cheap to call every frame.
    pub fn sync_echo_subscription(&mut self) {
        // The worker echoes every measured topic, independent of the active panel.
        let topics = self.get_sorted_measuring_topics();
        if topics != self.last_echo_topics {
            let _ = self.echo_tx.send(topics.clone());
            self.last_echo_topics = topics;
        }

        // When the selected topic changes, jump to that topic's tail rather than
        // carrying over the previous topic's scroll position.
        let selected = if self.current_panel == Panel::Measure {
            self.get_sorted_measuring_topics()
                .get(self.measure_selected_index)
                .cloned()
        } else {
            None
        };
        if selected != self.last_selected_echo_topic {
            self.last_selected_echo_topic = selected;
            self.echo_scroll = 0;
            self.echo_follow = true;
        }
    }

    /// Scroll the echo pane up by `n` lines (into history), detaching from tail.
    pub fn echo_scroll_up(&mut self, n: usize) {
        self.echo_follow = false;
        self.echo_scroll = self.echo_scroll.saturating_sub(n);
    }

    /// Scroll the echo pane down by `n` lines. Render clamps and re-attaches to
    /// the tail once the bottom is reached.
    pub fn echo_scroll_down(&mut self, n: usize) {
        self.echo_follow = false;
        self.echo_scroll = self.echo_scroll.saturating_add(n);
    }

    /// Half the echo viewport height, for Ctrl-U/Ctrl-D paging (min 1).
    pub fn echo_half_page(&self) -> usize {
        (self.echo_viewport / 2).max(1)
    }

    fn load_config() -> Config {
        let config_paths = [
            "hiroz-console.json",
            ".hiroz-console.json",
            "hu.json",
            ".hu.json",
        ];

        for path in &config_paths {
            if let Ok(content) = fs::read_to_string(path)
                && let Ok(config) = serde_json::from_str(&content)
            {
                return config;
            }
        }

        Config::default()
    }

    pub fn plugin_count(&self) -> usize {
        self.plugin_mgr.count()
    }

    pub fn update_graph_cache(&mut self) {
        let graph = &self.core.graph;
        self.cached_topics = graph.get_topic_names_and_types();
        self.cached_nodes = graph.get_node_names();
        self.cached_services = graph.get_service_names_and_types();

        // Keep lists in a stable, alphabetical order so navigation and the
        // detail/action lookups stay consistent frame-to-frame.
        self.cached_topics.sort_by(|a, b| a.0.cmp(&b.0));
        self.cached_services.sort_by(|a, b| a.0.cmp(&b.0));
        // Nodes are displayed as "<namespace>/<name>", so sort by that key.
        self.cached_nodes
            .sort_by(|a, b| (&a.1, &a.0).cmp(&(&b.1, &b.0)));

        self.cache_timestamp = std::time::Instant::now();
    }

    /// Topics matching the current filter, in display order.
    ///
    /// This is the single source of truth for what the Topics list shows, so
    /// `selected_index` resolves to the same item across rendering, navigation,
    /// and actions (rate/measure).
    pub fn filtered_topics(&self) -> Vec<(String, String)> {
        let filter_text = self.filter_input.to_lowercase();
        self.filter_items(&self.cached_topics, &filter_text, |(t, tn)| {
            vec![t.clone(), tn.clone()]
        })
    }

    /// Services matching the current filter, in display order.
    pub fn filtered_services(&self) -> Vec<(String, String)> {
        let filter_text = self.filter_input.to_lowercase();
        self.filter_items(&self.cached_services, &filter_text, |(s, tn)| {
            vec![s.clone(), tn.clone()]
        })
    }

    /// Nodes matching the current filter, in display order.
    pub fn filtered_nodes(&self) -> Vec<(String, String)> {
        let filter_text = self.filter_input.to_lowercase();
        self.filter_items(&self.cached_nodes, &filter_text, |(n, ns)| {
            vec![n.clone(), ns.clone()]
        })
    }

    /// Switch to a panel, remembering the current panel's selection and
    /// restoring the target panel's last-known selection.
    ///
    /// The Measure and Plugins panels track their own selection
    /// (`measure_selected_index`, `plugin_mgr.selected_index`), so they are
    /// left untouched here.
    pub fn set_panel(&mut self, panel: Panel) {
        if panel == self.current_panel {
            return;
        }

        let has_own_selection = |p: Panel| matches!(p, Panel::Measure | Panel::Plugins);

        if !has_own_selection(self.current_panel) {
            self.panel_selected
                .insert(self.current_panel, self.selected_index);
        }

        self.current_panel = panel;

        if !has_own_selection(panel) {
            // An out-of-range restore is clamped against the live list each frame.
            self.selected_index = self.panel_selected.get(&panel).copied().unwrap_or(0);
        }

        self.detail_scroll = 0;
    }

    pub fn select_next(&mut self) {
        match self.current_panel {
            Panel::Measure => {
                let max = self.monitor.measuring_topics.len();
                if max > 0 && self.measure_selected_index < max - 1 {
                    self.measure_selected_index += 1;
                }
            }
            Panel::Plugins => {
                self.plugin_mgr.select_next();
            }
            _ => {
                let max = match self.current_panel {
                    Panel::Topics => self.filtered_topics().len(),
                    Panel::Nodes => self.filtered_nodes().len(),
                    Panel::Services => self.filtered_services().len(),
                    _ => 0,
                };
                if max > 0 && self.selected_index < max - 1 {
                    self.selected_index += 1;
                    self.detail_scroll = 0;
                }
            }
        }
    }

    pub fn select_previous(&mut self) {
        match self.current_panel {
            Panel::Measure => {
                if self.measure_selected_index > 0 {
                    self.measure_selected_index -= 1;
                }
            }
            Panel::Plugins => {
                self.plugin_mgr.select_prev();
            }
            _ => {
                if self.selected_index > 0 {
                    self.selected_index -= 1;
                    self.detail_scroll = 0;
                }
            }
        }
    }

    pub fn scroll_detail_up(&mut self) {
        if self.detail_scroll > 0 {
            self.detail_scroll -= 1;
        }
    }

    pub fn scroll_detail_down(&mut self) {
        self.detail_scroll += 1;
    }

    /// Set a temporary status message that will auto-reset after timeout
    pub fn set_temp_status(&mut self, message: String) {
        self.status_message = message;
        self.status_message_time = Some(Instant::now());
    }

    /// Re-scan the plugin directories and reload plugins live, so a `.wasm`
    /// dropped in while the TUI is running shows up without a restart. This
    /// reinitializes the whole set (existing plugins get a fresh `startup`),
    /// since the WASM host is rebuilt on reload.
    #[cfg(feature = "wasm-plugins")]
    pub fn reload_plugins(&mut self) {
        match crate::plugin::wasm::load_plugins(self.core.clone()) {
            Ok((plugins, failed)) => {
                let loaded = plugins.len();
                let failed_n = failed.len();
                self.plugin_mgr.set_plugins(plugins);
                self.plugin_mgr.failed = failed;
                self.plugin_mgr.dispatch_startup();
                self.plugin_mgr.selected_index = 0;
                self.set_temp_status(if failed_n == 0 {
                    format!("Reloaded plugins: {loaded} loaded")
                } else {
                    format!("Reloaded plugins: {loaded} loaded, {failed_n} failed")
                });
            }
            Err(e) => self.set_temp_status(format!("Plugin reload failed: {e}")),
        }
    }

    #[cfg(not(feature = "wasm-plugins"))]
    pub fn reload_plugins(&mut self) {
        self.set_temp_status("WASM plugin support not compiled in".to_string());
    }

    /// Reset status message to default
    pub fn reset_status(&mut self) {
        self.status_message = DEFAULT_STATUS_MESSAGE.to_string();
        self.status_message_time = None;
    }

    /// Check and reset status message if timeout elapsed
    pub fn check_status_timeout(&mut self) {
        if let Some(time) = self.status_message_time
            && time.elapsed() > Duration::from_millis(STATUS_MESSAGE_TIMEOUT_MS)
        {
            self.reset_status();
        }
    }

    pub fn export_metrics(
        &self,
        filename: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut csv_content = String::from("topic,rate_hz,last_updated_seconds\n");
        for (topic, cache) in &self.monitor.rate_cache {
            let last_updated_secs = cache.last_updated.elapsed().as_secs_f64();
            csv_content.push_str(&format!(
                "{},{:.2},{:.1}\n",
                topic, cache.rate, last_updated_secs
            ));
        }
        fs::write(filename, csv_content)?;
        Ok(())
    }

    /// Toggle recording on/off
    pub fn toggle_recording(&mut self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let topics: Vec<String> = self.monitor.measuring_topics.iter().cloned().collect();
        self.recorder.toggle(&topics)
    }

    fn record_sample(&self) {
        if !self.recorder.is_active() {
            return;
        }
        let metrics = self.monitor.topic_metrics.lock();
        for (topic, tm) in metrics.iter() {
            self.recorder
                .record_sample(topic, tm.current_rate, tm.current_bandwidth);
        }
    }

    pub fn update_metrics(&mut self) {
        self.check_status_timeout();
        use std::sync::atomic::Ordering;
        if self.core.is_connected.load(Ordering::SeqCst) {
            self.connection_status = ConnectionStatus::Connected;
        } else {
            self.connection_status = ConnectionStatus::Disconnected;
        }
        self.monitor.cleanup_rate_cache();
        self.spinner_frame = (self.spinner_frame + 1) % 4;
    }

    pub async fn quick_measure_rate(
        &mut self,
        topic: &str,
        duration_secs: u64,
    ) -> Result<f64, Box<dyn std::error::Error + Send + Sync>> {
        let rate = self
            .monitor
            .quick_measure_rate(topic, Duration::from_secs(duration_secs))
            .await?;
        self.monitor.set_rate_cache(topic, rate);
        Ok(rate)
    }

    pub async fn toggle_measuring_topic(&mut self, topic: &str) {
        if self.monitor.measuring_topics.contains(topic) {
            self.monitor.remove_topic(topic).await;
            self.set_temp_status(format!("Removed {} from measurement", topic));
        } else {
            self.monitor.add_topic(topic).await;
            self.set_temp_status(format!("Added {} to measurement", topic));
        }
    }

    pub fn clear_measuring_topics(&mut self) {
        self.monitor.clear();
        self.set_temp_status("Cleared all measurements".to_string());
    }

    pub fn update_multi_metrics(&mut self) {
        self.monitor.update();
        self.record_sample();
    }

    pub fn is_measuring(&self, topic: &str) -> bool {
        self.monitor.measuring_topics.contains(topic)
    }

    /// Get context-sensitive status hint based on current focus and panel
    pub fn get_status_hint(&self) -> String {
        match self.current_panel {
            Panel::Measure => {
                if self.monitor.measuring_topics.is_empty() {
                    "Go to Topics (1) and press 'm' to add topics | ?:help q:quit".to_string()
                } else if self.focus_pane == FocusPane::Detail {
                    // Echo pane focused
                    "j/k:scroll Ctrl-U/D:page g/G:top/tail h:back | ?:help q:quit".to_string()
                } else {
                    let rec = if self.recorder.is_active() {
                        "w:stop[REC]"
                    } else {
                        "w:record"
                    };
                    format!("j/k:select l:echo {rec} r:clear | 1-5:panels ?:help q:quit")
                }
            }
            Panel::Plugins => {
                if self.plugin_count() == 0 && self.plugin_mgr.failed.is_empty() {
                    "No plugins. Drop a .wasm in HU_PLUGIN_PATH then R:reload | ?:help q:quit"
                        .to_string()
                } else {
                    "j/k:select t:tick R:reload | 1-5:panels ?:help q:quit".to_string()
                }
            }
            _ => {
                match self.focus_pane {
                    FocusPane::List => {
                        let panel_hints = match self.current_panel {
                            Panel::Topics => "r:rate m:measure",
                            Panel::Services | Panel::Nodes | Panel::Measure | Panel::Plugins => "",
                        };
                        let base = "j/k:nav l:detail Enter:drill-in /:filter";
                        if panel_hints.is_empty() {
                            format!("{} | Tab:panel ?:help q:quit", base)
                        } else {
                            format!("{} {} | Tab:panel ?:help q:quit", base, panel_hints)
                        }
                    }
                    FocusPane::Detail => {
                        match self.current_panel {
                            Panel::Nodes => {
                                // Nodes panel: toggle type name visibility
                                "Enter/Space:show/hide types h:list Esc:back PgUp/Dn:scroll | ?:help"
                                    .to_string()
                            }
                            _ => {
                                // Topics/Services: section navigation with toggle
                                "j/k:sections Enter/Space:toggle h:list Esc:back PgUp/Dn:scroll | ?:help"
                                    .to_string()
                            }
                        }
                    }
                }
            }
        }
    }
}
