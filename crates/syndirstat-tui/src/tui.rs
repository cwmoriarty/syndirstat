use std::collections::{HashMap, HashSet};
use std::io::{self, Stdout};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Tabs, Wrap};
use ratatui::{Frame, Terminal};
use syndirstat_core::archive::find_archive_duplicates;
use syndirstat_core::db::Database;
use syndirstat_core::dedupe::find_exact_duplicates;
use syndirstat_core::image_dedupe::find_image_duplicates;
use syndirstat_core::models::{
    ArchiveDedupeParams, BloatCategory, BloatEntry, DedupeMode, DuplicateGroup, DuplicateItem,
    DuplicateReport, ExactDedupeParams, HashAlgo, ImageDedupeParams, ScanOptions, ScanSnapshot,
    VideoDedupeParams,
};
use syndirstat_core::platform::{PlatformOps, RealPlatform};
use syndirstat_core::remediate::{
    KeepPolicy, RemediationAction, RemediationOp, RemediationOutcome, RemediationPlan,
    RemediationRequest, apply_keep_policy, execute_remediation, plan_remediation,
};
use syndirstat_core::scanner::Scanner;
use syndirstat_core::tree::NodeId;
use syndirstat_core::video_dedupe::find_video_duplicates;

/// `milkweed.app` dark-mode green accent (`#74c69d`).
pub const ACCENT: Color = Color::Rgb(116, 198, 157);
/// Soft `milkweed.app` green surface tint for selected rows.
pub const ACCENT_SURFACE: Color = Color::Rgb(24, 52, 40);
/// `milkweed.app` dark-mode on-accent ink (`#0c1f17`).
pub const ACCENT_INK: Color = Color::Rgb(12, 31, 23);

const TREEMAP_PALETTE: [Color; 6] = [
    Color::Rgb(116, 198, 157),
    Color::Rgb(82, 183, 136),
    Color::Rgb(64, 145, 108),
    Color::Rgb(45, 106, 79),
    Color::Rgb(74, 124, 157),
    Color::Rgb(108, 117, 125),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Explorer,
    Duplicates,
    BloatRadar,
}

impl ActiveTab {
    fn index(self) -> usize {
        match self {
            Self::Explorer => 0,
            Self::Duplicates => 1,
            Self::BloatRadar => 2,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Explorer => Self::Duplicates,
            Self::Duplicates => Self::BloatRadar,
            Self::BloatRadar => Self::Explorer,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Explorer => Self::BloatRadar,
            Self::Duplicates => Self::Explorer,
            Self::BloatRadar => Self::Duplicates,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExplorerSort {
    #[default]
    Size,
    Name,
    FileCount,
}

impl ExplorerSort {
    pub fn next(self) -> Self {
        match self {
            Self::Size => Self::Name,
            Self::Name => Self::FileCount,
            Self::FileCount => Self::Size,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Size => "Size",
            Self::Name => "Name",
            Self::FileCount => "Files",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExplorerEntry {
    pub node_id: NodeId,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub allocated: u64,
    pub file_count: u64,
    pub percent: f64,
    pub is_recycle: bool,
    pub is_syno_meta: bool,
    pub has_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusTone {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct PendingConfirmation {
    pub request: RemediationRequest,
    pub plan: RemediationPlan,
}

#[derive(Debug, Clone)]
struct BloatRow {
    category: BloatCategory,
    folder_label: &'static str,
    title: &'static str,
    guidance: &'static str,
    logical_bytes: u64,
    allocated_bytes: u64,
    file_count: u64,
    paths: Vec<String>,
}

enum DupRenderRow {
    GroupHeader(usize),
    Item { group_idx: usize, item_idx: usize },
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    format!("{val:.2} {}", UNITS[idx])
}

pub(crate) fn dedupe_mode_label(mode: DedupeMode) -> &'static str {
    match mode {
        DedupeMode::Exact => "exact",
        DedupeMode::Image => "image",
        DedupeMode::Video => "video",
        DedupeMode::Archive => "archive",
    }
}

pub(crate) fn run_dedupe_for_mode(
    snapshot: &ScanSnapshot,
    mode: DedupeMode,
    min_size: Option<u64>,
    hash_algo: HashAlgo,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
) -> Result<DuplicateReport, String> {
    let cancel = AtomicBool::new(false);
    run_dedupe_for_mode_cancellable(snapshot, mode, min_size, hash_algo, db, platform, &cancel)
}

pub(crate) fn run_dedupe_for_mode_cancellable(
    snapshot: &ScanSnapshot,
    mode: DedupeMode,
    min_size: Option<u64>,
    hash_algo: HashAlgo,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    cancel: &AtomicBool,
) -> Result<DuplicateReport, String> {
    let mut report = match mode {
        DedupeMode::Exact => {
            let params = ExactDedupeParams {
                min_size: min_size.unwrap_or(65_536),
                hash_algo,
                ..ExactDedupeParams::default()
            };
            find_exact_duplicates(cancel, snapshot, &params, db, platform, |_| {})?
        }
        DedupeMode::Image => {
            let params = ImageDedupeParams {
                min_size: min_size.unwrap_or(0),
                ..ImageDedupeParams::default()
            };
            find_image_duplicates(cancel, snapshot, &params, db, platform, |_| {})?
        }
        DedupeMode::Video => {
            let params = VideoDedupeParams {
                min_size: min_size.unwrap_or(0),
                ..VideoDedupeParams::default()
            };
            find_video_duplicates(cancel, snapshot, &params, db, platform, |_| {})?
        }
        DedupeMode::Archive => {
            let params = ArchiveDedupeParams {
                min_size: min_size.unwrap_or(65_536),
                ..ArchiveDedupeParams::default()
            };
            find_archive_duplicates(cancel, snapshot, &params, db, platform, |_| {})?
        }
    };
    apply_keep_policy(&mut report, &KeepPolicy::default());
    Ok(report)
}

struct PendingDedupeScan {
    mode: DedupeMode,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<DuplicateReport, String>>,
}

/// Interactive TUI application state decoupled from terminal I/O for unit testing.
pub struct AppState {
    pub snapshot: ScanSnapshot,
    pub active_tab: ActiveTab,
    pub should_quit: bool,
    pub show_help: bool,

    // Tab 1: Explorer
    pub dir_stack: Vec<NodeId>,
    pub explorer_entries: Vec<ExplorerEntry>,
    pub explorer_selected: usize,
    pub explorer_list_state: ListState,
    pub explorer_sort: ExplorerSort,
    explorer_page_size: usize,

    // Tab 2: Duplicates
    pub active_mode: DedupeMode,
    pub reports: HashMap<DedupeMode, DuplicateReport>,
    pub mode_errors: HashMap<DedupeMode, String>,
    pub selected_targets: HashMap<DedupeMode, HashSet<(usize, usize)>>,
    pub dup_cursor: Option<(usize, usize)>,
    pub dup_list_state: ListState,
    dup_page_size: usize,
    pending_scan: Option<PendingDedupeScan>,
    pub remediation_action: RemediationAction,
    pub preview_plan: Option<RemediationPlan>,
    pub confirm_pending: Option<PendingConfirmation>,
    pub last_outcome: Option<RemediationOutcome>,

    // Tab 3: DSM Bloat Radar
    pub bloat_selected: usize,

    // Shared services & status bar
    status_message: String,
    status_tone: StatusTone,
    platform: Arc<dyn PlatformOps>,
    db: Option<Arc<Database>>,
}

impl AppState {
    pub fn new(
        snapshot: ScanSnapshot,
        initial_mode: DedupeMode,
        platform: Arc<dyn PlatformOps>,
        db: Option<Arc<Database>>,
    ) -> Self {
        let dir_stack = if snapshot.tree.is_empty() {
            Vec::new()
        } else {
            vec![snapshot.tree.root_id()]
        };
        let mut state = Self {
            snapshot,
            active_tab: ActiveTab::Explorer,
            should_quit: false,
            show_help: false,
            dir_stack,
            explorer_entries: Vec::new(),
            explorer_selected: 0,
            explorer_list_state: ListState::default(),
            explorer_sort: ExplorerSort::Size,
            explorer_page_size: 10,
            active_mode: initial_mode,
            reports: HashMap::new(),
            mode_errors: HashMap::new(),
            selected_targets: HashMap::new(),
            dup_cursor: None,
            dup_list_state: ListState::default(),
            dup_page_size: 10,
            pending_scan: None,
            remediation_action: RemediationAction::Recycle,
            preview_plan: None,
            confirm_pending: None,
            last_outcome: None,
            bloat_selected: 0,
            status_message: "Ready. Use Tab to switch views, ? for help.".to_string(),
            status_tone: StatusTone::Info,
            platform,
            db,
        };
        state.rebuild_explorer_entries();
        state
    }

    /// Inserts a precomputed duplicate report (used in tests or preloaded workflows).
    #[cfg(test)]
    pub fn set_report(&mut self, mode: DedupeMode, report: DuplicateReport) {
        self.reports.insert(mode, report);
        self.mode_errors.remove(&mode);
        self.selected_targets.entry(mode).or_default().clear();
        if self.active_mode == mode {
            self.reset_dup_cursor();
        }
    }

    pub fn active_report(&self) -> Option<&DuplicateReport> {
        self.reports.get(&self.active_mode)
    }

    pub fn current_dir_path(&self) -> PathBuf {
        let root = Path::new(&self.snapshot.root_path);
        match self.dir_stack.last().copied() {
            Some(id) if !self.snapshot.tree.is_empty() => self.snapshot.tree.node_os_path(id, root),
            _ => root.to_path_buf(),
        }
    }

    pub fn selected_count_for_active_mode(&self) -> usize {
        self.selected_targets
            .get(&self.active_mode)
            .map(HashSet::len)
            .unwrap_or(0)
    }

    pub fn is_item_selected(&self, group_idx: usize, item_idx: usize) -> bool {
        self.selected_targets
            .get(&self.active_mode)
            .is_some_and(|set| set.contains(&(group_idx, item_idx)))
    }

    #[cfg(test)]
    pub fn status_message(&self) -> &str {
        &self.status_message
    }

    fn set_status(&mut self, tone: StatusTone, msg: impl Into<String>) {
        self.status_tone = tone;
        self.status_message = msg.into();
    }

    #[cfg(test)]
    pub fn is_scanning(&self) -> bool {
        self.pending_scan.is_some()
    }

    #[cfg(test)]
    pub fn load_mode_sync(&mut self, mode: DedupeMode) {
        self.active_mode = mode;
        self.cancel_pending_scan();
        self.ensure_active_mode_loaded();
    }

    #[cfg(test)]
    pub fn ensure_active_mode_loaded(&mut self) {
        let mode = self.active_mode;
        if self.reports.contains_key(&mode) || self.mode_errors.contains_key(&mode) {
            return;
        }
        match run_dedupe_for_mode(
            &self.snapshot,
            mode,
            None,
            HashAlgo::Blake3,
            self.db.as_deref(),
            self.platform.as_ref(),
        ) {
            Ok(report) => {
                let groups = report.groups_count;
                let reclaim = format_bytes(report.physical_reclaimable_bytes);
                self.reports.insert(mode, report);
                self.reset_dup_cursor();
                self.set_status(
                    StatusTone::Info,
                    format!(
                        "Loaded {} mode: {} groups ({} physical reclaimable).",
                        dedupe_mode_label(mode),
                        groups,
                        reclaim
                    ),
                );
            }
            Err(err) => {
                self.mode_errors.insert(mode, err.clone());
                self.dup_cursor = None;
                self.set_status(StatusTone::Error, format!("Scan failed: {err}"));
            }
        }
    }

    pub fn start_active_mode_scan(&mut self) {
        let mode = self.active_mode;
        if self.reports.contains_key(&mode) || self.mode_errors.contains_key(&mode) {
            return;
        }
        if self.pending_scan.as_ref().is_some_and(|p| p.mode == mode) {
            return;
        }
        self.cancel_pending_scan();

        let snapshot = self.snapshot.clone();
        let platform = Arc::clone(&self.platform);
        let db = self.db.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();

        let spawn_res = std::thread::Builder::new()
            .name(format!("tui-dedupe-{}", dedupe_mode_label(mode)))
            .spawn(move || {
                let res = run_dedupe_for_mode_cancellable(
                    &snapshot,
                    mode,
                    None,
                    HashAlgo::Blake3,
                    db.as_deref(),
                    platform.as_ref(),
                    &cancel_worker,
                );
                let _ = tx.send(res);
            });

        if let Err(err) = spawn_res {
            let msg = format!("Failed to spawn duplicate scan thread: {err}");
            self.mode_errors.insert(mode, msg.clone());
            self.set_status(StatusTone::Error, msg);
            return;
        }

        self.pending_scan = Some(PendingDedupeScan { mode, cancel, rx });
        self.dup_cursor = None;
        self.set_status(
            StatusTone::Info,
            format!(
                "Scanning {} mode... (press Esc or q to cancel)",
                dedupe_mode_label(mode)
            ),
        );
    }

    pub fn cancel_pending_scan(&mut self) -> bool {
        if let Some(pending) = self.pending_scan.take() {
            pending.cancel.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn poll_pending_scan(&mut self) -> bool {
        let Some(ref pending) = self.pending_scan else {
            return false;
        };
        match pending.rx.try_recv() {
            Ok(Ok(report)) => {
                let mode = pending.mode;
                self.pending_scan = None;
                let groups = report.groups_count;
                let reclaim = format_bytes(report.physical_reclaimable_bytes);
                self.reports.insert(mode, report);
                if self.active_mode == mode {
                    self.reset_dup_cursor();
                    *self.dup_list_state.offset_mut() = 0;
                }
                self.set_status(
                    StatusTone::Info,
                    format!(
                        "Loaded {} mode: {} groups ({} physical reclaimable).",
                        dedupe_mode_label(mode),
                        groups,
                        reclaim
                    ),
                );
                true
            }
            Ok(Err(err)) => {
                let mode = pending.mode;
                let was_cancelled = pending.cancel.load(Ordering::Acquire);
                self.pending_scan = None;
                if was_cancelled {
                    self.set_status(StatusTone::Info, "Scan cancelled.");
                } else {
                    self.mode_errors.insert(mode, err.clone());
                    self.dup_cursor = None;
                    self.set_status(StatusTone::Error, format!("Scan failed: {err}"));
                }
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                let mode = pending.mode;
                self.pending_scan = None;
                let msg = "Background scan thread exited unexpectedly".to_string();
                self.mode_errors.insert(mode, msg.clone());
                self.dup_cursor = None;
                self.set_status(StatusTone::Error, format!("Scan failed: {msg}"));
                true
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }

        // Ctrl+C always quits cleanly so terminal is restored.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.cancel_pending_scan();
            self.should_quit = true;
            return;
        }

        // Confirmation prompt captures input exclusively for safety.
        if self.confirm_pending.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.execute_confirmed_remediation(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.confirm_pending = None;
                    self.set_status(StatusTone::Info, "Remediation cancelled.");
                }
                _ => {}
            }
            return;
        }

        // Global navigation keys.
        match key.code {
            KeyCode::Char('q') => {
                self.cancel_pending_scan();
                self.should_quit = true;
                return;
            }
            KeyCode::Esc => {
                if self.cancel_pending_scan() {
                    self.set_status(StatusTone::Info, "Scan cancelled.");
                    return;
                }
            }
            KeyCode::Char('?') => {
                self.show_help = !self.show_help;
                return;
            }
            KeyCode::Tab => {
                self.switch_tab(self.active_tab.next());
                return;
            }
            KeyCode::BackTab => {
                self.switch_tab(self.active_tab.prev());
                return;
            }
            _ => {}
        }

        match self.active_tab {
            ActiveTab::Explorer => self.handle_explorer_key(key.code),
            ActiveTab::Duplicates => self.handle_duplicates_key(key.code),
            ActiveTab::BloatRadar => self.handle_bloat_key(key.code),
        }
    }

    fn switch_tab(&mut self, tab: ActiveTab) {
        self.active_tab = tab;
        if tab == ActiveTab::Duplicates {
            self.start_active_mode_scan();
        }
    }

    fn sync_explorer_list_selection(&mut self) {
        if self.explorer_entries.is_empty() {
            self.explorer_list_state.select(None);
        } else {
            self.explorer_list_state
                .select(Some(self.explorer_selected));
        }
    }

    fn handle_explorer_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.explorer_selected = self.explorer_selected.saturating_sub(1);
                self.sync_explorer_list_selection();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.explorer_entries.is_empty() {
                    self.explorer_selected =
                        (self.explorer_selected + 1).min(self.explorer_entries.len() - 1);
                    self.sync_explorer_list_selection();
                }
            }
            KeyCode::PageUp => {
                self.explorer_selected = self
                    .explorer_selected
                    .saturating_sub(self.explorer_page_size.max(1));
                self.sync_explorer_list_selection();
            }
            KeyCode::PageDown => {
                if !self.explorer_entries.is_empty() {
                    self.explorer_selected = (self.explorer_selected
                        + self.explorer_page_size.max(1))
                    .min(self.explorer_entries.len() - 1);
                    self.sync_explorer_list_selection();
                }
            }
            KeyCode::Home => {
                self.explorer_selected = 0;
                *self.explorer_list_state.offset_mut() = 0;
                self.sync_explorer_list_selection();
            }
            KeyCode::End => {
                if !self.explorer_entries.is_empty() {
                    self.explorer_selected = self.explorer_entries.len() - 1;
                    self.sync_explorer_list_selection();
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(entry) = self.explorer_entries.get(self.explorer_selected).cloned() {
                    if entry.is_dir {
                        self.dir_stack.push(entry.node_id);
                        self.explorer_selected = 0;
                        *self.explorer_list_state.offset_mut() = 0;
                        self.rebuild_explorer_entries();
                        self.set_status(
                            StatusTone::Info,
                            format!("Entered {}", self.current_dir_path().display()),
                        );
                    } else {
                        self.set_status(
                            StatusTone::Info,
                            format!("File: {} ({})", entry.name, format_bytes(entry.size)),
                        );
                    }
                }
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                if self.dir_stack.len() > 1 {
                    let exited = self.dir_stack.pop();
                    self.rebuild_explorer_entries();
                    self.explorer_selected = exited
                        .and_then(|id| self.explorer_entries.iter().position(|e| e.node_id == id))
                        .unwrap_or(0);
                    *self.explorer_list_state.offset_mut() = 0;
                    self.sync_explorer_list_selection();
                    self.set_status(
                        StatusTone::Info,
                        format!("Directory: {}", self.current_dir_path().display()),
                    );
                }
            }
            KeyCode::Char('s') => {
                self.explorer_sort = self.explorer_sort.next();
                self.explorer_selected = 0;
                *self.explorer_list_state.offset_mut() = 0;
                self.rebuild_explorer_entries();
                self.set_status(
                    StatusTone::Info,
                    format!("Sorted by {}", self.explorer_sort.label()),
                );
            }
            KeyCode::Char('b') => {
                self.switch_tab(ActiveTab::BloatRadar);
            }
            _ => {}
        }
    }

    fn handle_duplicates_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('1') => self.switch_dedupe_mode(DedupeMode::Exact),
            KeyCode::Char('2') => self.switch_dedupe_mode(DedupeMode::Image),
            KeyCode::Char('3') => self.switch_dedupe_mode(DedupeMode::Video),
            KeyCode::Char('4') => self.switch_dedupe_mode(DedupeMode::Archive),
            KeyCode::Up | KeyCode::Char('k') => self.move_dup_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_dup_cursor(1),
            KeyCode::PageUp => self.move_dup_cursor(-(self.dup_page_size.max(1) as isize)),
            KeyCode::PageDown => self.move_dup_cursor(self.dup_page_size.max(1) as isize),
            KeyCode::Home => {
                self.reset_dup_cursor();
                *self.dup_list_state.offset_mut() = 0;
            }
            KeyCode::End => {
                self.move_dup_cursor(isize::MAX / 2);
            }
            KeyCode::Char(' ') => self.toggle_current_dup_item(),
            KeyCode::Char('a') => self.auto_select_non_keepers(),
            KeyCode::Char('m') => {
                self.remediation_action = match self.remediation_action {
                    RemediationAction::Recycle => RemediationAction::Reflink,
                    RemediationAction::Reflink => RemediationAction::Hardlink,
                    _ => RemediationAction::Recycle,
                };
                self.preview_plan = None;
                self.set_status(
                    StatusTone::Info,
                    format!(
                        "Remediation action set to {}.",
                        action_label(self.remediation_action)
                    ),
                );
            }
            KeyCode::Char('p') => self.run_dry_run_preview(),
            KeyCode::Char('x') => self.request_remediation_confirmation(),
            _ => {}
        }
    }

    fn handle_bloat_key(&mut self, code: KeyCode) {
        let len = bloat_rows(&self.snapshot).len();
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.bloat_selected = self.bloat_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                self.bloat_selected = (self.bloat_selected + 1).min(len - 1);
            }
            KeyCode::Home => {
                self.bloat_selected = 0;
            }
            KeyCode::End if len > 0 => {
                self.bloat_selected = len - 1;
            }
            _ => {}
        }
    }

    fn switch_dedupe_mode(&mut self, mode: DedupeMode) {
        self.active_mode = mode;
        self.preview_plan = None;
        self.last_outcome = None;
        *self.dup_list_state.offset_mut() = 0;
        self.start_active_mode_scan();
        self.reset_dup_cursor();
    }

    fn reset_dup_cursor(&mut self) {
        self.dup_cursor = self.reports.get(&self.active_mode).and_then(|r| {
            r.groups
                .iter()
                .enumerate()
                .find(|(_, g)| !g.items.is_empty())
                .map(|(gi, _)| (gi, 0))
        });
    }

    fn move_dup_cursor(&mut self, delta: isize) {
        let Some(report) = self.reports.get(&self.active_mode) else {
            self.dup_cursor = None;
            return;
        };
        let mut flat = Vec::new();
        for (gi, g) in report.groups.iter().enumerate() {
            for ii in 0..g.items.len() {
                flat.push((gi, ii));
            }
        }
        if flat.is_empty() {
            self.dup_cursor = None;
            return;
        }
        let cur_idx = self
            .dup_cursor
            .and_then(|c| flat.iter().position(|&x| x == c))
            .unwrap_or(0);
        let next_idx = if delta < 0 {
            cur_idx.saturating_sub((-delta) as usize)
        } else {
            cur_idx.saturating_add(delta as usize).min(flat.len() - 1)
        };
        self.dup_cursor = Some(flat[next_idx]);
    }

    fn toggle_current_dup_item(&mut self) {
        let Some((gi, ii)) = self.dup_cursor else {
            return;
        };
        let Some(report) = self.reports.get(&self.active_mode) else {
            return;
        };
        let Some(group) = report.groups.get(gi) else {
            return;
        };
        let Some(item) = group.items.get(ii) else {
            return;
        };

        if item.virtual_archive_entry {
            self.set_status(
                StatusTone::Warning,
                "Blocked: virtual archive entry is read-only and cannot be selected.",
            );
            return;
        }
        if item.locked_keeper {
            self.set_status(
                StatusTone::Warning,
                "Blocked: locked keeper is protected by policy.",
            );
            return;
        }

        let currently_selected = self.is_item_selected(gi, ii);
        if !currently_selected {
            let remaining_unselected = group
                .items
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != ii && !self.is_item_selected(gi, *idx))
                .count();
            if remaining_unselected == 0 {
                self.set_status(
                    StatusTone::Warning,
                    "Blocked: at least one keeper must remain unselected in each group.",
                );
                return;
            }
        }

        let set = self.selected_targets.entry(self.active_mode).or_default();
        if currently_selected {
            set.remove(&(gi, ii));
            self.set_status(StatusTone::Info, format!("Deselected {}", item.path));
        } else {
            set.insert((gi, ii));
            self.set_status(StatusTone::Info, format!("Selected {}", item.path));
        }
        self.preview_plan = None;
    }

    fn auto_select_non_keepers(&mut self) {
        let mode = self.active_mode;
        let Some(report) = self.reports.get_mut(&mode) else {
            self.set_status(StatusTone::Warning, "No duplicate report loaded.");
            return;
        };

        apply_keep_policy(report, &KeepPolicy::default());

        let mut selected = HashSet::new();
        let mut groups_touched = 0usize;
        for (gi, group) in report.groups.iter().enumerate() {
            if group.items.len() < 2 {
                continue;
            }
            let keeper_idx = group
                .items
                .iter()
                .position(|item| item.is_keeper)
                .unwrap_or(0);
            let mut group_had_target = false;
            for (ii, item) in group.items.iter().enumerate() {
                if ii == keeper_idx
                    || item.is_keeper
                    || item.locked_keeper
                    || item.virtual_archive_entry
                {
                    continue;
                }
                selected.insert((gi, ii));
                group_had_target = true;
            }
            if group_had_target {
                groups_touched += 1;
            }
        }
        let count = selected.len();
        self.selected_targets.insert(mode, selected);
        self.preview_plan = None;
        self.set_status(
            StatusTone::Success,
            format!("Auto-selected {count} non-keeper targets across {groups_touched} groups."),
        );
    }

    fn build_remediation_request(&self, dry_run: bool) -> Result<RemediationRequest, String> {
        let report = self
            .reports
            .get(&self.active_mode)
            .ok_or_else(|| "No duplicate report loaded.".to_string())?;
        let selected = self
            .selected_targets
            .get(&self.active_mode)
            .cloned()
            .unwrap_or_default();
        if selected.is_empty() {
            return Err("No items selected. Press Space or 'a' to select duplicates.".to_string());
        }

        let mut operations = Vec::new();
        for (gi, group) in report.groups.iter().enumerate() {
            let mut chosen_targets = Vec::new();
            for (ii, item) in group.items.iter().enumerate() {
                if selected.contains(&(gi, ii)) {
                    if item.virtual_archive_entry || item.locked_keeper {
                        return Err(format!(
                            "Protected or virtual item cannot be remediated: {}",
                            item.path
                        ));
                    }
                    chosen_targets.push(item.path.clone());
                }
            }
            if chosen_targets.is_empty() {
                continue;
            }

            // Pick the unselected keeper (preferring policy keeper if still unselected).
            let keeper = group
                .items
                .iter()
                .enumerate()
                .find(|(ii, item)| !selected.contains(&(gi, *ii)) && item.is_keeper)
                .or_else(|| {
                    group
                        .items
                        .iter()
                        .enumerate()
                        .find(|(ii, _)| !selected.contains(&(gi, *ii)))
                })
                .map(|(_, item)| item)
                .ok_or_else(|| format!("Group {} has no unselected keeper remaining.", group.id))?;

            operations.push(RemediationOp {
                group_id: group.id.clone(),
                keeper_path: keeper.path.clone(),
                target_paths: chosen_targets,
            });
        }

        if operations.is_empty() {
            return Err("No valid operations built from selection.".to_string());
        }

        Ok(RemediationRequest {
            action: self.remediation_action,
            dry_run,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: self.snapshot.root_path.clone(),
            operations,
        })
    }

    fn run_dry_run_preview(&mut self) {
        let req = match self.build_remediation_request(true) {
            Ok(req) => req,
            Err(msg) => {
                self.set_status(StatusTone::Warning, msg);
                return;
            }
        };
        match plan_remediation(&req, self.platform.as_ref()) {
            Ok(plan) => {
                let summary = format!(
                    "Dry-run ({}): {} eligible | True Space Freed: {} | Apparent: {}",
                    action_label(plan.action),
                    plan.eligible_count,
                    format_bytes(plan.physical_freed_bytes),
                    format_bytes(plan.apparent_bytes),
                );
                self.preview_plan = Some(plan);
                self.set_status(StatusTone::Success, summary);
            }
            Err(err) => {
                self.preview_plan = None;
                self.set_status(StatusTone::Error, format!("Preview failed: {err}"));
            }
        }
    }

    fn request_remediation_confirmation(&mut self) {
        let dry_req = match self.build_remediation_request(true) {
            Ok(req) => req,
            Err(msg) => {
                self.set_status(StatusTone::Warning, msg);
                return;
            }
        };
        let plan = match plan_remediation(&dry_req, self.platform.as_ref()) {
            Ok(plan) => plan,
            Err(err) => {
                self.set_status(StatusTone::Error, format!("Cannot prepare action: {err}"));
                return;
            }
        };
        if plan.eligible_count == 0 {
            self.preview_plan = Some(plan);
            self.set_status(
                StatusTone::Warning,
                "No selected items are eligible for remediation.",
            );
            return;
        }
        let mut exec_req = dry_req;
        exec_req.dry_run = false;
        self.preview_plan = Some(plan.clone());
        self.confirm_pending = Some(PendingConfirmation {
            request: exec_req,
            plan,
        });
        self.set_status(
            StatusTone::Warning,
            "Confirm remediation: press 'y' to execute or 'n'/Esc to cancel.",
        );
    }

    fn execute_confirmed_remediation(&mut self) {
        let Some(pending) = self.confirm_pending.take() else {
            return;
        };
        match execute_remediation(&pending.request, self.platform.as_ref(), self.db.as_deref()) {
            Ok(outcome) => {
                let succeeded_paths: HashSet<String> = outcome
                    .results
                    .iter()
                    .filter(|r| r.succeeded && !r.skipped)
                    .map(|r| r.target_path.clone())
                    .collect();

                if let Some(report) = self.reports.get_mut(&self.active_mode)
                    && !succeeded_paths.is_empty()
                {
                    prune_remediated_targets(report, &succeeded_paths);
                }
                self.selected_targets
                    .entry(self.active_mode)
                    .or_default()
                    .clear();
                self.preview_plan = None;
                self.reset_dup_cursor();

                let msg = format!(
                    "Executed {}: {} succeeded, {} failed | True Space Freed: {}",
                    action_label(pending.request.action),
                    outcome.succeeded,
                    outcome.failed,
                    format_bytes(outcome.physical_freed_bytes),
                );
                let tone = if outcome.failed > 0 {
                    StatusTone::Warning
                } else {
                    StatusTone::Success
                };
                self.last_outcome = Some(outcome);
                self.set_status(tone, msg);
            }
            Err(err) => {
                self.set_status(StatusTone::Error, format!("Remediation failed: {err}"));
            }
        }
    }

    fn rebuild_explorer_entries(&mut self) {
        let tree = &self.snapshot.tree;
        if tree.is_empty() {
            self.explorer_entries.clear();
            return;
        }
        let Some(dir_id) = self.dir_stack.last().copied() else {
            self.explorer_entries.clear();
            return;
        };
        let parent_size = tree.node(dir_id).size;
        let children = tree.children(dir_id);
        let child_sum: u64 = children.iter().map(|&cid| tree.node(cid).size).sum();
        let denom = if parent_size > 0 {
            parent_size
        } else {
            child_sum
        };

        let mut entries: Vec<ExplorerEntry> = children
            .iter()
            .map(|&cid| {
                let node = tree.node(cid);
                let is_dir = node.is_dir();
                let file_count = if is_dir {
                    tree.dir_counts(cid).files
                } else {
                    1
                };
                let percent = if denom > 0 {
                    (node.size as f64 / denom as f64) * 100.0
                } else {
                    0.0
                };
                ExplorerEntry {
                    node_id: cid,
                    name: tree.name_lossy(cid).into_owned(),
                    is_dir,
                    size: node.size,
                    allocated: node.allocated,
                    file_count,
                    percent,
                    is_recycle: node.is_recycle(),
                    is_syno_meta: node.is_syno_meta(),
                    has_error: node.has_error(),
                }
            })
            .collect();

        match self.explorer_sort {
            ExplorerSort::Size => entries.sort_by(|a, b| {
                b.size
                    .cmp(&a.size)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
            ExplorerSort::Name => entries.sort_by(|a, b| {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| b.size.cmp(&a.size))
            }),
            ExplorerSort::FileCount => entries.sort_by(|a, b| {
                b.file_count
                    .cmp(&a.file_count)
                    .then_with(|| b.size.cmp(&a.size))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
        }

        self.explorer_entries = entries;
        if self.explorer_entries.is_empty() {
            self.explorer_selected = 0;
        } else {
            self.explorer_selected = self.explorer_selected.min(self.explorer_entries.len() - 1);
        }
        self.sync_explorer_list_selection();
    }
}

fn action_label(action: RemediationAction) -> &'static str {
    match action {
        RemediationAction::Recycle => "#recycle",
        RemediationAction::Reflink => "reflink",
        RemediationAction::Hardlink => "hardlink",
        RemediationAction::Delete => "delete",
    }
}

fn prune_remediated_targets(report: &mut DuplicateReport, removed_paths: &HashSet<String>) {
    report.groups.retain_mut(|group| {
        group
            .items
            .retain(|item| !removed_paths.contains(&item.path));
        group.items.len() >= 2
    });
    report.groups_count = report.groups.len();
    report.file_groups_count = report
        .groups
        .iter()
        .filter(|g| g.kind != syndirstat_core::models::DedupeGroupKind::Folder)
        .count();
    report.folder_groups_count = report.groups_count.saturating_sub(report.file_groups_count);
    report.duplicate_files_count = report
        .groups
        .iter()
        .map(|g| g.items.len().saturating_sub(1))
        .sum();
    report.reclaimable_bytes = report.groups.iter().map(|g| g.reclaimable_bytes).sum();
    report.physical_reclaimable_bytes = report
        .groups
        .iter()
        .map(|g| g.physical_reclaimable_bytes)
        .sum();
}

fn bloat_rows(snapshot: &ScanSnapshot) -> Vec<BloatRow> {
    let specs: [(BloatCategory, &'static str, &'static str, &'static str); 5] = [
        (
            BloatCategory::SynoMetadata,
            "@eaDir / @syno_ea",
            "Synology Metadata & Thumbnails",
            "Thumbnails and index metadata. Excluded from deduplication by default; deleting forces DSM re-indexing.",
        ),
        (
            BloatCategory::RecycleBin,
            "#recycle",
            "Shared Folder Recycle Bin",
            "Deleted files held per share. Empty via DSM Control Panel -> Shared Folder -> Empty Recycle Bin.",
        ),
        (
            BloatCategory::Snapshots,
            "#snapshot / @sharesnap",
            "Btrfs Snapshots",
            "Read-only Btrfs snapshots. Blocks stay pinned until older snapshots expire in Snapshot Replication.",
        ),
        (
            BloatCategory::Docker,
            "@docker",
            "Container Manager / Docker",
            "Container layers and volumes. Clean unused images via Container Manager or `docker system prune`.",
        ),
        (
            BloatCategory::SynologyDrive,
            "@synologydrive",
            "Synology Drive Versions",
            "Drive file version history database. Lower max versions in Synology Drive Admin Console before pruning.",
        ),
    ];

    let mut rows: Vec<BloatRow> = specs
        .into_iter()
        .map(|(cat, folder_label, title, guidance)| {
            let entry: Option<&BloatEntry> = snapshot.bloat_report.get(cat);
            BloatRow {
                category: cat,
                folder_label,
                title,
                guidance,
                logical_bytes: entry.map_or(0, |e| e.logical_bytes),
                allocated_bytes: entry.map_or(0, |e| e.allocated_bytes),
                file_count: entry.map_or(0, |e| e.file_count),
                paths: entry.map_or_else(Vec::new, |e| e.paths.clone()),
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
            .then_with(|| a.category.cmp(&b.category))
    });
    rows
}

fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> u16 {
    let w = width.max(1) as usize;
    let total: usize = lines.iter().map(|l| l.width().max(1).div_ceil(w)).sum();
    u16::try_from(total).unwrap_or(u16::MAX)
}

/// Renders the current `AppState` into a Ratatui `Frame`.
pub fn render(frame: &mut Frame<'_>, state: &mut AppState) {
    let area = frame.area();
    let footer_lines = build_footer_lines(state);
    let max_footer = (area.height / 2).max(2);
    let footer_height = wrapped_line_count(&footer_lines, area.width).clamp(2, max_footer);
    let root_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(footer_height),
        ])
        .split(area);

    render_header(frame, root_chunks[0], state);

    match state.active_tab {
        ActiveTab::Explorer => render_explorer(frame, root_chunks[1], state),
        ActiveTab::Duplicates => render_duplicates(frame, root_chunks[1], state),
        ActiveTab::BloatRadar => render_bloat_radar(frame, root_chunks[1], state),
    }

    render_footer_lines(frame, root_chunks[2], footer_lines);

    if let Some(pending) = &state.confirm_pending {
        render_confirm_modal(frame, area, pending);
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let titles = ["Explorer", "Duplicates", "DSM Bloat Radar"]
        .into_iter()
        .map(|t| Line::from(format!(" {t} ")));
    let tabs = Tabs::new(titles)
        .select(state.active_tab.index())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    format!(" SynDirStat SSH TUI • {} ", state.snapshot.root_path),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                )),
        )
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(ACCENT_INK)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, area);
}

fn render_explorer(frame: &mut Frame<'_>, area: Rect, state: &mut AppState) {
    // Path & summary bar (2+ wrapped lines inside borders so nothing clips at 80 cols)
    let cur_path = state.current_dir_path();
    let cur_node = state
        .dir_stack
        .last()
        .copied()
        .filter(|_| !state.snapshot.tree.is_empty())
        .map(|id| {
            (
                state.snapshot.tree.node(id),
                state.snapshot.tree.dir_counts(id),
            )
        });
    let summary_lines = match cur_node {
        Some((node, counts)) => vec![
            Line::from(Span::styled(
                format!(" {}", cur_path.display()),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!(
                    " Size: {} | Alloc: {} | {}f/{}d | Sort [s]: {}",
                    format_bytes(node.size),
                    format_bytes(node.allocated),
                    counts.files,
                    counts.dirs,
                    state.explorer_sort.label()
                ),
                Style::default().fg(Color::Gray),
            )),
        ],
        None => vec![
            Line::from(format!(" {}", cur_path.display())),
            Line::from(Span::styled(
                " Empty tree",
                Style::default().fg(Color::Gray),
            )),
        ],
    };
    let folder_inner_w = area.width.saturating_sub(2).max(1);
    let folder_bar_height = (wrapped_line_count(&summary_lines, folder_inner_w) + 2).clamp(4, 6);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(folder_bar_height),
            Constraint::Length(4),
            Constraint::Min(4),
        ])
        .split(area);

    let path_bar = Paragraph::new(summary_lines)
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(" Folder "),
        );
    frame.render_widget(path_bar, chunks[0]);

    // Compact proportional treemap bar
    render_treemap_strip(frame, chunks[1], &state.explorer_entries);

    // Directory listing
    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" Entries (Enter/→: open, Backspace/←: up, s: sort, b: Bloat) ");
    let inner = list_block.inner(chunks[2]);
    frame.render_widget(list_block, chunks[2]);
    state.explorer_page_size = usize::from(inner.height.max(1));

    if state.explorer_entries.is_empty() {
        let empty = Paragraph::new("  (empty directory)").style(Style::default().fg(Color::Gray));
        frame.render_widget(empty, inner);
        return;
    }

    let items: Vec<ListItem<'_>> = state
        .explorer_entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let selected = idx == state.explorer_selected;
            let bar = usage_bar(entry.percent, 10);
            let mut tags = String::new();
            if entry.is_recycle {
                tags.push_str(" [#recycle]");
            }
            if entry.is_syno_meta {
                tags.push_str(" [@eaDir]");
            }
            if entry.has_error {
                tags.push_str(" [err]");
            }
            let display_name = if entry.is_dir {
                format!("{}/", entry.name)
            } else {
                entry.name.clone()
            };
            let prefix = if selected { "▸ " } else { "  " };
            let line = Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default().fg(if selected { ACCENT } else { Color::DarkGray }),
                ),
                Span::styled(
                    format!("[{bar}] "),
                    Style::default().fg(if selected {
                        ACCENT
                    } else {
                        Color::Rgb(82, 183, 136)
                    }),
                ),
                Span::styled(
                    format!("{:>5.1}% ", entry.percent),
                    Style::default().fg(Color::Gray),
                ),
                Span::styled(
                    format!("{:>10} ", format_bytes(entry.size)),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{:>6}f ", entry.file_count),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    display_name,
                    Style::default()
                        .fg(if entry.is_dir { ACCENT } else { Color::White })
                        .add_modifier(if entry.is_dir || selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(tags, Style::default().fg(Color::Yellow)),
            ]);
            ListItem::new(line)
        })
        .collect();

    state
        .explorer_list_state
        .select(Some(state.explorer_selected));
    let list = List::new(items).highlight_style(
        Style::default()
            .bg(ACCENT_SURFACE)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, inner, &mut state.explorer_list_state);
}

fn render_treemap_strip(frame: &mut Frame<'_>, area: Rect, entries: &[ExplorerEntry]) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" Treemap ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height == 0 || entries.is_empty() {
        return;
    }

    let total: u64 = entries.iter().map(|e| e.size).sum();
    if total == 0 {
        let msg = Paragraph::new(" (0 B total)").style(Style::default().fg(Color::DarkGray));
        frame.render_widget(msg, inner);
        return;
    }

    let total_width = inner.width as usize;
    let mut bar_spans = Vec::new();
    let mut legend_spans = Vec::new();
    let mut used = 0usize;

    // Show up to 5 largest entries as distinct blocks; group remainder as "other".
    let mut sorted_by_size: Vec<&ExplorerEntry> = entries.iter().filter(|e| e.size > 0).collect();
    sorted_by_size.sort_by_key(|a| std::cmp::Reverse(a.size));

    let max_segments = 5usize.min(sorted_by_size.len());
    let mut slices: Vec<(String, u64, Color)> = Vec::new();
    let mut accounted = 0u64;
    for (idx, entry) in sorted_by_size.iter().take(max_segments).enumerate() {
        slices.push((
            entry.name.clone(),
            entry.size,
            TREEMAP_PALETTE[idx % TREEMAP_PALETTE.len()],
        ));
        accounted = accounted.saturating_add(entry.size);
    }
    if total > accounted {
        slices.push((
            "other".to_string(),
            total - accounted,
            TREEMAP_PALETTE[TREEMAP_PALETTE.len() - 1],
        ));
    }

    let len = slices.len();
    for (idx, (name, size, bg)) in slices.into_iter().enumerate() {
        let remaining_slots = len - idx - 1;
        let width = if idx + 1 == len {
            total_width.saturating_sub(used)
        } else {
            let raw = ((size as f64 / total as f64) * total_width as f64).round() as usize;
            let max_allowed = total_width.saturating_sub(used + remaining_slots);
            raw.max(1).min(max_allowed)
        };
        if width == 0 {
            continue;
        }
        used += width;
        let pct = (size as f64 / total as f64) * 100.0;
        let label = if width >= 8 {
            let max_name = width.saturating_sub(5);
            let short_name: String = name.chars().take(max_name).collect();
            format!(" {short_name:<w$}", w = width - 1)
        } else {
            " ".repeat(width)
        };
        let fg = if idx <= 1 { ACCENT_INK } else { Color::White };
        bar_spans.push(Span::styled(
            label,
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
        ));

        if idx < 4 {
            let short: String = name.chars().take(12).collect();
            legend_spans.push(Span::styled("■ ", Style::default().fg(bg)));
            legend_spans.push(Span::styled(
                format!("{short} {pct:.0}%  "),
                Style::default().fg(Color::Gray),
            ));
        }
    }

    let mut lines = vec![Line::from(bar_spans)];
    if inner.height >= 2 {
        lines.push(Line::from(legend_spans));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_duplicates(frame: &mut Frame<'_>, area: Rect, state: &mut AppState) {
    let has_preview = state.preview_plan.is_some();
    let has_warnings = state
        .active_report()
        .is_some_and(|r| !r.warnings.is_empty());

    let mut constraints = vec![Constraint::Length(4)];
    if has_warnings {
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Min(5));
    if has_preview {
        constraints.push(Constraint::Length(4));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut chunk_idx = 0usize;
    render_duplicates_toolbar(frame, chunks[chunk_idx], state);
    chunk_idx += 1;

    if has_warnings {
        if let Some(report) = state.active_report() {
            let warn_text = report.warnings.join(" | ");
            let warn = Paragraph::new(warn_text)
                .style(Style::default().fg(Color::Yellow))
                .wrap(Wrap { trim: true })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Yellow))
                        .title(" Warnings "),
                );
            frame.render_widget(warn, chunks[chunk_idx]);
        }
        chunk_idx += 1;
    }

    render_duplicates_list(frame, chunks[chunk_idx], state);
    chunk_idx += 1;

    if let Some(plan) = &state.preview_plan {
        let warn_note = if plan.warnings.is_empty() {
            String::new()
        } else {
            format!(" | Note: {}", plan.warnings[0])
        };
        let text = vec![
            Line::from(vec![
                Span::styled(
                    "Dry-Run Preview: ",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "Action={} | Eligible={} | True Space Freed={} | Apparent={} | Pinned={}{}",
                    action_label(plan.action),
                    plan.eligible_count,
                    format_bytes(plan.physical_freed_bytes),
                    format_bytes(plan.apparent_bytes),
                    format_bytes(plan.pinned_bytes),
                    warn_note
                )),
            ]),
            Line::from(Span::styled(
                "Press 'x' to execute with confirmation, or 'm' to switch #recycle / reflink / hardlink.",
                Style::default().fg(Color::Gray),
            )),
        ];
        let preview = Paragraph::new(text).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(" True Space Freed Preview "),
        );
        frame.render_widget(preview, chunks[chunk_idx]);
    }
}

fn render_duplicates_toolbar(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let modes = [
        (DedupeMode::Exact, "1 Exact"),
        (DedupeMode::Image, "2 Images"),
        (DedupeMode::Video, "3 Videos"),
        (DedupeMode::Archive, "4 Archives"),
    ];

    let mut tier_spans = Vec::new();
    for (idx, (mode, label)) in modes.into_iter().enumerate() {
        if idx > 0 {
            tier_spans.push(Span::styled(" | ", Style::default().fg(Color::DarkGray)));
        }
        if mode == state.active_mode {
            tier_spans.push(Span::styled(
                format!("[{label}]"),
                Style::default()
                    .fg(ACCENT_INK)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            tier_spans.push(Span::styled(
                format!(" {label} "),
                Style::default().fg(Color::Gray),
            ));
        }
    }

    let stats_line = if let Some(report) = state.active_report() {
        Line::from(Span::styled(
            format!(
                "Groups: {} | Reclaim: {} | Selected: {} | Action [m]: {}",
                report.groups_count,
                format_bytes(report.physical_reclaimable_bytes),
                state.selected_count_for_active_mode(),
                action_label(state.remediation_action),
            ),
            Style::default().fg(Color::White),
        ))
    } else if state
        .pending_scan
        .as_ref()
        .is_some_and(|p| p.mode == state.active_mode)
    {
        Line::from(Span::styled(
            format!(
                "Scanning {}... | Action [m]: {}",
                dedupe_mode_label(state.active_mode),
                action_label(state.remediation_action),
            ),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        Line::from(Span::styled(
            format!(
                "Groups: - | Reclaim: - | Selected: {} | Action [m]: {}",
                state.selected_count_for_active_mode(),
                action_label(state.remediation_action),
            ),
            Style::default().fg(Color::Gray),
        ))
    };

    let toolbar = Paragraph::new(vec![Line::from(tier_spans), stats_line])
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(" Duplicate Tiers (1-4 switch, Space select, a auto, p preview, x exec) "),
        );
    frame.render_widget(toolbar, area);
}

fn render_duplicates_list(frame: &mut Frame<'_>, area: Rect, state: &mut AppState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" Duplicate Groups ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    state.dup_page_size = usize::from(inner.height.max(1));

    if let Some(err) = state.mode_errors.get(&state.active_mode) {
        let p = Paragraph::new(format!("Error: {err}"))
            .style(Style::default().fg(Color::Red))
            .wrap(Wrap { trim: true });
        frame.render_widget(p, inner);
        return;
    }

    if state
        .pending_scan
        .as_ref()
        .is_some_and(|p| p.mode == state.active_mode)
    {
        let p = Paragraph::new(format!(
            "Scanning... (press Esc or q to cancel) [{} mode]",
            dedupe_mode_label(state.active_mode)
        ))
        .style(Style::default().fg(ACCENT))
        .wrap(Wrap { trim: true });
        frame.render_widget(p, inner);
        return;
    }

    let Some(report) = state.active_report() else {
        let p = Paragraph::new("No duplicate report loaded (press 1-4 to scan).")
            .style(Style::default().fg(Color::Gray))
            .wrap(Wrap { trim: true });
        frame.render_widget(p, inner);
        return;
    };

    if report.groups.is_empty() {
        let p = Paragraph::new(format!(
            "No duplicates found in {} mode.",
            dedupe_mode_label(state.active_mode)
        ))
        .style(Style::default().fg(Color::Gray));
        frame.render_widget(p, inner);
        return;
    }

    let mut rows: Vec<DupRenderRow> = Vec::new();
    let mut selected_flat_row: Option<usize> = None;

    for (gi, group) in report.groups.iter().enumerate() {
        rows.push(DupRenderRow::GroupHeader(gi));
        for ii in 0..group.items.len() {
            if state.dup_cursor == Some((gi, ii)) {
                selected_flat_row = Some(rows.len());
            }
            rows.push(DupRenderRow::Item {
                group_idx: gi,
                item_idx: ii,
            });
        }
    }

    let list_items: Vec<ListItem<'_>> = rows
        .iter()
        .map(|row| match row {
            DupRenderRow::GroupHeader(gi) => {
                let g = &report.groups[*gi];
                ListItem::new(format_group_header(*gi, g))
            }
            DupRenderRow::Item {
                group_idx,
                item_idx,
            } => {
                let g = &report.groups[*group_idx];
                let item = &g.items[*item_idx];
                let is_cursor = state.dup_cursor == Some((*group_idx, *item_idx));
                let is_selected = state.is_item_selected(*group_idx, *item_idx);
                let is_effective_keeper =
                    !is_selected && is_group_effective_keeper(state, *group_idx, *item_idx, g);
                ListItem::new(format_duplicate_item_line(
                    item,
                    is_cursor,
                    is_selected,
                    is_effective_keeper,
                ))
            }
        })
        .collect();

    state.dup_list_state.select(selected_flat_row);
    let list = List::new(list_items).highlight_style(
        Style::default()
            .bg(ACCENT_SURFACE)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, inner, &mut state.dup_list_state);
}

fn is_group_effective_keeper(
    state: &AppState,
    group_idx: usize,
    item_idx: usize,
    group: &DuplicateGroup,
) -> bool {
    if !state.is_item_selected(group_idx, item_idx) && group.items[item_idx].is_keeper {
        return true;
    }
    group
        .items
        .iter()
        .enumerate()
        .find(|(idx, item)| !state.is_item_selected(group_idx, *idx) && item.is_keeper)
        .or_else(|| {
            group
                .items
                .iter()
                .enumerate()
                .find(|(idx, _)| !state.is_item_selected(group_idx, *idx))
        })
        .is_some_and(|(idx, _)| idx == item_idx)
}

fn format_group_header(idx: usize, group: &DuplicateGroup) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            format!("Group #{} ", idx + 1),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "• {} • Reclaimable {} (Physical {})",
                format_bytes(group.size),
                format_bytes(group.reclaimable_bytes),
                format_bytes(group.physical_reclaimable_bytes),
            ),
            Style::default().fg(Color::Gray),
        ),
    ];
    if let Some(sim) = group.similarity_pct {
        spans.push(Span::styled(
            format!(" • {sim:.1}% match"),
            Style::default().fg(ACCENT),
        ));
    }
    if let Some(offset) = group.clip_offset_secs {
        spans.push(Span::styled(
            format!(" • offset {offset:.1}s"),
            Style::default().fg(Color::Cyan),
        ));
    }
    if group.already_reflinked {
        spans.push(Span::styled(
            " [REFLINKED]",
            Style::default().fg(Color::DarkGray),
        ));
    }
    Line::from(spans)
}

fn format_duplicate_item_line(
    item: &DuplicateItem,
    is_cursor: bool,
    is_selected: bool,
    is_effective_keeper: bool,
) -> Line<'static> {
    let cursor = if is_cursor { "▸" } else { " " };
    let (checkbox, cb_color) = if item.virtual_archive_entry {
        ("[RO]", Color::Yellow)
    } else if item.locked_keeper {
        ("[LK]", Color::Cyan)
    } else if is_selected {
        ("[x]", Color::Red)
    } else {
        ("[ ]", Color::Gray)
    };

    let mut spans = vec![
        Span::styled(
            format!("  {cursor} "),
            Style::default().fg(if is_cursor { ACCENT } else { Color::DarkGray }),
        ),
        Span::styled(
            format!("{checkbox} "),
            Style::default().fg(cb_color).add_modifier(Modifier::BOLD),
        ),
    ];

    if is_effective_keeper {
        spans.push(Span::styled(
            "[KEEP] ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    if item.virtual_archive_entry {
        spans.push(Span::styled(
            "[ARCHIVE] ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if item.corrupt {
        spans.push(Span::styled(
            "[CORRUPT] ",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }

    spans.push(Span::styled(
        format!("{:>10} ", format_bytes(item.size)),
        Style::default().fg(Color::White),
    ));

    if let Some(sim) = item.similarity_pct {
        spans.push(Span::styled(
            format!("{sim:>5.1}% "),
            Style::default().fg(ACCENT),
        ));
    }
    if let (Some(w), Some(h)) = (item.width, item.height) {
        spans.push(Span::styled(
            format!("{w}x{h} "),
            Style::default().fg(Color::Gray),
        ));
    }
    if let Some(offset) = item.clip_offset_secs {
        spans.push(Span::styled(
            format!("offset:{offset:.1}s "),
            Style::default().fg(Color::Cyan),
        ));
    }

    spans.push(Span::styled(
        item.path.clone(),
        Style::default().fg(if item.corrupt {
            Color::Red
        } else if item.virtual_archive_entry {
            Color::Gray
        } else {
            Color::White
        }),
    ));

    if item.corrupt
        && let Some(reason) = &item.defect_reason
    {
        spans.push(Span::styled(
            format!(" ({reason})"),
            Style::default().fg(Color::Red),
        ));
    }

    Line::from(spans)
}

fn render_bloat_radar(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let rows = bloat_rows(&state.snapshot);
    let selected = state.bloat_selected.min(rows.len().saturating_sub(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(8), Constraint::Length(8)])
        .split(area);

    let total_bloat: u64 = rows.iter().map(|r| r.allocated_bytes).sum();
    let total_alloc = state.snapshot.total_allocated.max(1);

    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(format!(
            " DSM Bloat Radar • Total Reclaimable/Tracked: {} ",
            format_bytes(total_bloat)
        ));
    let inner = list_block.inner(chunks[0]);
    frame.render_widget(list_block, chunks[0]);

    let list_items: Vec<ListItem<'_>> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let pct = (row.allocated_bytes as f64 / total_alloc as f64) * 100.0;
            let bar = usage_bar(pct, 10);
            let is_sel = idx == selected;
            let line = Line::from(vec![
                Span::styled(
                    if is_sel { "▸ " } else { "  " },
                    Style::default().fg(if is_sel { ACCENT } else { Color::DarkGray }),
                ),
                Span::styled(
                    format!("[{bar}] "),
                    Style::default().fg(if row.allocated_bytes > 0 {
                        ACCENT
                    } else {
                        Color::DarkGray
                    }),
                ),
                Span::styled(
                    format!("{:<22} ", row.folder_label),
                    Style::default()
                        .fg(if row.allocated_bytes > 0 {
                            ACCENT
                        } else {
                            Color::Gray
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{:>10} ", format_bytes(row.allocated_bytes)),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("({} files) ", row.file_count),
                    Style::default().fg(Color::Gray),
                ),
                Span::styled(row.title, Style::default().fg(Color::Gray)),
            ]);
            ListItem::new(line)
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(selected));
    let list = List::new(list_items).highlight_style(
        Style::default()
            .bg(ACCENT_SURFACE)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, inner, &mut list_state);

    // Guidance & paths pane
    let row = &rows[selected];
    let paths_line = if row.paths.is_empty() {
        "Detected paths: none".to_string()
    } else {
        format!("Detected paths: {}", row.paths.join(", "))
    };
    let stale_line = if state.snapshot.bloat_report.stale_files > 0 {
        format!(
            "Stale files (>{}d untouched): {} ({} files)",
            state.snapshot.bloat_report.stale_access_days,
            format_bytes(state.snapshot.bloat_report.stale_bytes),
            state.snapshot.bloat_report.stale_files
        )
    } else {
        "Stale files: none detected in current threshold.".to_string()
    };

    let detail = Paragraph::new(vec![
        Line::from(vec![
            Span::styled(
                format!("{} — ", row.folder_label),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::raw(row.guidance),
        ]),
        Line::from(Span::styled(paths_line, Style::default().fg(Color::Gray))),
        Line::from(Span::styled(
            stale_line,
            Style::default().fg(Color::DarkGray),
        )),
    ])
    .wrap(Wrap { trim: true })
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(" Cleanup Guidance "),
    );
    frame.render_widget(detail, chunks[1]);
}

fn build_footer_lines(state: &AppState) -> Vec<Line<'static>> {
    let status_color = match state.status_tone {
        StatusTone::Info => Color::White,
        StatusTone::Success => ACCENT,
        StatusTone::Warning => Color::Yellow,
        StatusTone::Error => Color::Red,
    };

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" {} ", state.status_message),
            Style::default().fg(status_color),
        )),
        Line::from(Span::styled(
            " Tab/Shift+Tab: switch tabs | ↑↓/jk/PgUp/PgDn: move | ?: help | q: quit ",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    if state.show_help {
        lines.push(Line::from(Span::styled(
            " Explorer: Enter/→ open dir | Backspace/← parent | s sort | b Bloat Radar ",
            Style::default().fg(ACCENT),
        )));
        lines.push(Line::from(Span::styled(
            " Duplicates: 1 Exact 2 Images 3 Videos 4 Archives | Space select | a auto-keep | m action | p preview | x execute ",
            Style::default().fg(ACCENT),
        )));
        lines.push(Line::from(Span::styled(
            " Safety: Virtual [ARCHIVE] entries and last keeper in any group are never selectable; execution prompts [y/n]. ",
            Style::default().fg(Color::Gray),
        )));
    }

    lines
}

fn render_footer_lines(frame: &mut Frame<'_>, area: Rect, lines: Vec<Line<'static>>) {
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
}

fn render_confirm_modal(frame: &mut Frame<'_>, area: Rect, pending: &PendingConfirmation) {
    let width = area.width.min(72);
    let inner_width = width.saturating_sub(2).max(1);

    let mut text = vec![
        Line::from(Span::styled(
            format!(
                "Execute {} on {} duplicate item(s)?",
                action_label(pending.request.action),
                pending.plan.eligible_count
            ),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(format!(
            "True Space Freed: {}  |  Apparent: {}  |  Pinned: {}",
            format_bytes(pending.plan.physical_freed_bytes),
            format_bytes(pending.plan.apparent_bytes),
            format_bytes(pending.plan.pinned_bytes),
        )),
    ];

    if !pending.plan.warnings.is_empty() {
        text.push(Line::from(""));
        for warning in &pending.plan.warnings {
            text.push(Line::from(Span::styled(
                format!("Warning: {warning}"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
        }
    }

    text.push(Line::from(""));
    text.push(Line::from(vec![
        Span::styled(
            "[y] Confirm and execute",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw("    "),
        Span::styled(
            "[n / Esc] Cancel",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    let content_lines = wrapped_line_count(&text, inner_width);
    let height = (content_lines + 2).max(9).min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let modal = Paragraph::new(text).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .title(Span::styled(
                " Confirm Remediation ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    frame.render_widget(modal, popup);
}

fn usage_bar(percent: f64, width: usize) -> String {
    let clamped = percent.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn open_optional_db(db_path: Option<PathBuf>) -> Result<Option<Arc<Database>>, String> {
    if let Some(raw) = db_path {
        let dir = if raw
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "db" | "sqlite" | "sqlite3"))
            || raw.is_file()
        {
            match raw.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            }
        } else {
            raw
        };
        let db = Database::new(&dir).map_err(|e| format!("failed to open database: {e}"))?;
        return Ok(Some(Arc::new(db)));
    }

    // Best-effort persistent DB in standard local directory if available.
    let default_dir = if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".syndirstat")
    } else {
        PathBuf::from(".syndirstat")
    };
    Ok(Database::new(&default_dir).ok().map(Arc::new))
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Terminal<CrosstermBackend<Stdout>>> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.hide_cursor()?;
        Ok(terminal)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
}

fn install_panic_hook() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

/// Runs the interactive Ratatui SSH TUI for `path`.
pub fn run_tui(
    path: PathBuf,
    initial_mode: DedupeMode,
    db_path: Option<PathBuf>,
) -> Result<(), String> {
    let db = open_optional_db(db_path)?;
    let platform: Arc<dyn PlatformOps> = Arc::new(RealPlatform);
    let scanner = Scanner::new(Arc::new(RealPlatform));
    let snapshot = scanner
        .scan_path(&path, ScanOptions::default())
        .map_err(|e| e.to_string())?;

    let mut state = AppState::new(snapshot, initial_mode, platform, db);
    if initial_mode != DedupeMode::Exact {
        state.active_tab = ActiveTab::Duplicates;
        state.start_active_mode_scan();
    }

    install_panic_hook();
    let _guard = TerminalGuard;
    let mut terminal = TerminalGuard::enter().map_err(|e| format!("terminal init failed: {e}"))?;

    let res = run_event_loop(&mut terminal, &mut state);
    state.cancel_pending_scan();
    let _ = terminal.show_cursor();
    res
}

fn run_event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut AppState,
) -> Result<(), String> {
    while !state.should_quit {
        state.poll_pending_scan();
        terminal
            .draw(|frame| render(frame, state))
            .map_err(|e| format!("draw failed: {e}"))?;

        if event::poll(Duration::from_millis(100)).map_err(|e| format!("event poll failed: {e}"))?
            && let Event::Key(key) = event::read().map_err(|e| format!("event read failed: {e}"))?
        {
            state.handle_key(key);
            state.poll_pending_scan();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ratatui::backend::TestBackend;
    use syndirstat_core::models::{BloatReport, DedupeGroupKind, SnapshotSummary};
    use tempfile::TempDir;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn scan_temp_dir(dir: &TempDir) -> ScanSnapshot {
        let scanner = Scanner::new(Arc::new(RealPlatform));
        scanner
            .scan_path(dir.path(), ScanOptions::default())
            .expect("scan succeeds")
    }

    #[test]
    fn explorer_navigation_and_sort_cycling() {
        let tmp = TempDir::new().unwrap();
        let sub_a = tmp.path().join("alpha");
        let sub_b = tmp.path().join("beta");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        fs::write(sub_a.join("one.bin"), vec![1u8; 4096]).unwrap();
        fs::write(sub_b.join("a.bin"), vec![2u8; 512]).unwrap();
        fs::write(sub_b.join("b.bin"), vec![3u8; 512]).unwrap();
        fs::write(sub_b.join("c.bin"), vec![4u8; 512]).unwrap();

        let snap = scan_temp_dir(&tmp);
        let mut state = AppState::new(snap, DedupeMode::Exact, Arc::new(RealPlatform), None);

        // Default sort is Size: alpha (4096 B) before beta (1536 B).
        assert_eq!(state.explorer_sort, ExplorerSort::Size);
        assert_eq!(state.explorer_entries[0].name, "alpha");
        assert_eq!(state.explorer_entries[1].name, "beta");

        // Cycle sort -> Name: alpha, beta
        state.handle_key(key(KeyCode::Char('s')));
        assert_eq!(state.explorer_sort, ExplorerSort::Name);
        assert_eq!(state.explorer_entries[0].name, "alpha");

        // Cycle sort -> FileCount: beta (3 files) before alpha (1 file)
        state.handle_key(key(KeyCode::Char('s')));
        assert_eq!(state.explorer_sort, ExplorerSort::FileCount);
        assert_eq!(state.explorer_entries[0].name, "beta");

        // Drill into beta
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.dir_stack.len(), 2);
        assert_eq!(state.explorer_entries.len(), 3);

        // Go back up via Backspace
        state.handle_key(key(KeyCode::Backspace));
        assert_eq!(state.dir_stack.len(), 1);
        assert_eq!(state.explorer_entries[state.explorer_selected].name, "beta");

        // Tab cycling: Explorer -> Duplicates -> BloatRadar -> Explorer
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.active_tab, ActiveTab::Duplicates);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.active_tab, ActiveTab::BloatRadar);
        state.handle_key(key(KeyCode::BackTab));
        assert_eq!(state.active_tab, ActiveTab::Duplicates);
        state.handle_key(key(KeyCode::BackTab));
        assert_eq!(state.active_tab, ActiveTab::Explorer);
    }

    #[test]
    fn duplicates_keeper_safety_guard_and_remediation_flow() {
        let tmp = TempDir::new().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let file_a = dir_a.join("keep.bin");
        let file_b = dir_b.join("dup.bin");
        fs::write(&file_a, vec![77u8; 4096]).unwrap();
        fs::write(&file_b, vec![77u8; 4096]).unwrap();

        let snap = scan_temp_dir(&tmp);
        let mut state = AppState::new(snap, DedupeMode::Exact, Arc::new(RealPlatform), None);

        // Construct a report containing a normal group AND an archive group with a virtual entry.
        let mut normal_keep = DuplicateItem::new(
            file_a.to_string_lossy().into_owned(),
            "keep.bin".into(),
            4096,
            4096,
            100,
            1,
            1,
            false,
        );
        normal_keep.is_keeper = true;
        let normal_dup = DuplicateItem::new(
            file_b.to_string_lossy().into_owned(),
            "dup.bin".into(),
            4096,
            4096,
            200,
            1,
            2,
            false,
        );

        let mut virtual_item = DuplicateItem::new(
            "/tmp/archive.zip::inner.bin".into(),
            "inner.bin".into(),
            1024,
            0,
            100,
            0,
            0,
            false,
        );
        virtual_item.virtual_archive_entry = true;
        virtual_item.locked_keeper = true;
        virtual_item.is_keeper = true;

        let report = DuplicateReport {
            snapshot_id: "s1".into(),
            root_path: tmp.path().to_string_lossy().into_owned(),
            min_size_bytes: 1024,
            hash_algo: HashAlgo::Blake3,
            mode: DedupeMode::Exact,
            groups_count: 2,
            file_groups_count: 2,
            duplicate_files_count: 1,
            reclaimable_bytes: 4096,
            physical_reclaimable_bytes: 4096,
            groups: vec![
                DuplicateGroup {
                    id: "g1".into(),
                    kind: DedupeGroupKind::File,
                    hash: "h1".into(),
                    size: 4096,
                    reclaimable_bytes: 4096,
                    physical_reclaimable_bytes: 4096,
                    items: vec![normal_keep, normal_dup],
                    mode: DedupeMode::Exact,
                    ..Default::default()
                },
                DuplicateGroup {
                    id: "g2".into(),
                    kind: DedupeGroupKind::ArchiveEntry,
                    hash: "h2".into(),
                    size: 1024,
                    items: vec![virtual_item],
                    mode: DedupeMode::Archive,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        state.set_report(DedupeMode::Exact, report);
        state.active_tab = ActiveTab::Duplicates;

        // Cursor starts on (0, 0) keep.bin; select keep.bin -> allowed because dup.bin remains unselected.
        state.handle_key(key(KeyCode::Char(' ')));
        assert!(state.is_item_selected(0, 0));

        // Move to (0, 1) dup.bin and try to select it -> MUST BE BLOCKED (last keeper guard).
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Char(' ')));
        assert!(!state.is_item_selected(0, 1));
        assert!(state.status_message().contains("at least one keeper"));

        // Move to (1, 0) virtual archive entry -> MUST BE BLOCKED (read-only virtual entry).
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Char(' ')));
        assert!(!state.is_item_selected(1, 0));
        assert!(state.status_message().contains("virtual archive entry"));

        // Press 'a' -> auto-selects non-keepers (0, 1) only.
        state.handle_key(key(KeyCode::Char('a')));
        assert!(!state.is_item_selected(0, 0));
        assert!(state.is_item_selected(0, 1));
        assert!(!state.is_item_selected(1, 0));

        // Press 'p' -> dry-run preview without modifying files.
        state.handle_key(key(KeyCode::Char('p')));
        let preview = state.preview_plan.as_ref().expect("preview plan computed");
        assert_eq!(preview.eligible_count, 1);
        assert_eq!(preview.apparent_bytes, 4096);
        assert!(file_a.exists());
        assert!(file_b.exists());

        // Press 'x' -> opens confirmation prompt, does not execute yet.
        state.handle_key(key(KeyCode::Char('x')));
        assert!(state.confirm_pending.is_some());
        assert!(file_b.exists());

        // Press 'n' -> cancels confirmation without touching disk.
        state.handle_key(key(KeyCode::Char('n')));
        assert!(state.confirm_pending.is_none());
        assert!(file_b.exists());

        // Press 'x' then 'y' -> executes #recycle remediation safely.
        state.handle_key(key(KeyCode::Char('x')));
        assert!(state.confirm_pending.is_some());
        state.handle_key(key(KeyCode::Char('y')));
        assert!(state.confirm_pending.is_none());
        assert!(file_a.exists());
        assert!(!file_b.exists());
        assert!(tmp.path().join("#recycle/b/dup.bin").exists());
        let outcome = state.last_outcome.as_ref().expect("outcome recorded");
        assert_eq!(outcome.succeeded, 1);
        assert!(!outcome.dry_run);
    }

    #[test]
    fn renders_all_three_tabs_cleanly_on_test_backend() {
        let tmp = TempDir::new().unwrap();
        let media = tmp.path().join("media");
        let recycle = tmp.path().join("#recycle");
        fs::create_dir_all(&media).unwrap();
        fs::create_dir_all(&recycle).unwrap();
        fs::write(media.join("clip.mp4"), vec![9u8; 2048]).unwrap();
        fs::write(recycle.join("old.bin"), vec![8u8; 1024]).unwrap();

        let mut snap = scan_temp_dir(&tmp);
        snap.bloat_report = BloatReport {
            entries: vec![BloatEntry {
                category: BloatCategory::RecycleBin,
                logical_bytes: 1024,
                allocated_bytes: 1024,
                file_count: 1,
                paths: vec![recycle.to_string_lossy().into_owned()],
            }],
            stale_bytes: 512,
            stale_files: 1,
            stale_access_days: 365,
        };

        let mut video_a = DuplicateItem::new(
            media.join("clip.mp4").to_string_lossy().into_owned(),
            "clip.mp4".into(),
            2048,
            2048,
            100,
            1,
            10,
            false,
        );
        video_a.is_keeper = true;
        video_a.width = Some(1920);
        video_a.height = Some(1080);

        let mut video_b = DuplicateItem::new(
            media
                .join("clip_corrupt.mp4")
                .to_string_lossy()
                .into_owned(),
            "clip_corrupt.mp4".into(),
            2048,
            2048,
            200,
            1,
            11,
            false,
        );
        video_b.corrupt = true;
        video_b.defect_reason = Some("truncated stream".into());
        video_b.similarity_pct = Some(96.5);
        video_b.clip_offset_secs = Some(14.2);

        let video_report = DuplicateReport {
            snapshot_id: SnapshotSummary {
                id: snap.id.clone(),
                created_at: snap.created_at.clone(),
                volume_path: snap.volume_path.clone(),
                root_path: snap.root_path.clone(),
                total_bytes: snap.total_bytes,
                total_allocated: snap.total_allocated,
                total_files: snap.total_files,
                total_dirs: snap.total_dirs,
                duration_secs: snap.duration_secs,
                top_children: Vec::new(),
            }
            .id,
            root_path: snap.root_path.clone(),
            mode: DedupeMode::Video,
            groups_count: 1,
            file_groups_count: 1,
            duplicate_files_count: 1,
            reclaimable_bytes: 2048,
            physical_reclaimable_bytes: 2048,
            groups: vec![DuplicateGroup {
                id: "vg1".into(),
                kind: DedupeGroupKind::Video,
                hash: "vh1".into(),
                size: 2048,
                reclaimable_bytes: 2048,
                physical_reclaimable_bytes: 2048,
                similarity_pct: Some(96.5),
                clip_offset_secs: Some(14.2),
                mode: DedupeMode::Video,
                items: vec![video_a, video_b],
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut state = AppState::new(snap, DedupeMode::Video, Arc::new(RealPlatform), None);
        state.set_report(DedupeMode::Video, video_report);

        let backend = TestBackend::new(110, 32);
        let mut terminal = Terminal::new(backend).unwrap();

        // Tab 1: Explorer
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let tab1 = buffer_text(&terminal);
        assert!(tab1.contains("Treemap"));
        assert!(tab1.contains("media/"));

        // Toggle help overlay
        state.handle_key(key(KeyCode::Char('?')));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let with_help = buffer_text(&terminal);
        assert!(with_help.contains("Space select"));

        // Tab 2: Duplicates (Videos)
        state.handle_key(key(KeyCode::Tab));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let tab2 = buffer_text(&terminal);
        assert!(tab2.contains("[CORRUPT]"));
        assert!(tab2.contains("offset:14.2s"));
        assert!(tab2.contains("96.5%"));

        // Tab 3: DSM Bloat Radar
        state.handle_key(key(KeyCode::Tab));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let tab3 = buffer_text(&terminal);
        assert!(tab3.contains("DSM Bloat Radar"));
        assert!(tab3.contains("@eaDir"));
        assert!(tab3.contains("#recycle"));
        assert!(tab3.contains("#snapshot"));
        assert!(tab3.contains("@docker"));
        assert!(tab3.contains("@synologydrive"));
    }

    #[test]
    fn mode_switching_action_cycling_and_confirm_modal_render() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("x.bin"), vec![1u8; 256]).unwrap();
        fs::write(tmp.path().join("y.bin"), vec![1u8; 256]).unwrap();
        let snap = scan_temp_dir(&tmp);
        let mut state = AppState::new(snap, DedupeMode::Exact, Arc::new(RealPlatform), None);

        // 'b' jumps from Explorer straight to Bloat Radar
        state.handle_key(key(KeyCode::Char('b')));
        assert_eq!(state.active_tab, ActiveTab::BloatRadar);

        // Switch back to Duplicates via Shift+Tab and test tier switching (1, 2, 3, 4)
        state.handle_key(key(KeyCode::BackTab));
        assert_eq!(state.active_tab, ActiveTab::Duplicates);
        state.load_mode_sync(DedupeMode::Exact);
        assert!(state.reports.contains_key(&DedupeMode::Exact));

        state.handle_key(key(KeyCode::Char('2')));
        assert_eq!(state.active_mode, DedupeMode::Image);
        state.load_mode_sync(DedupeMode::Image);
        assert!(state.reports.contains_key(&DedupeMode::Image));

        state.handle_key(key(KeyCode::Char('3')));
        assert_eq!(state.active_mode, DedupeMode::Video);
        state.load_mode_sync(DedupeMode::Video);
        assert!(state.reports.contains_key(&DedupeMode::Video));

        state.handle_key(key(KeyCode::Char('4')));
        assert_eq!(state.active_mode, DedupeMode::Archive);
        state.load_mode_sync(DedupeMode::Archive);
        assert!(state.reports.contains_key(&DedupeMode::Archive));

        state.handle_key(key(KeyCode::Char('1')));
        assert_eq!(state.active_mode, DedupeMode::Exact);

        // Cycle remediation action via 'm': Recycle -> Reflink -> Hardlink -> Recycle
        assert_eq!(state.remediation_action, RemediationAction::Recycle);
        state.handle_key(key(KeyCode::Char('m')));
        assert_eq!(state.remediation_action, RemediationAction::Reflink);
        state.handle_key(key(KeyCode::Char('m')));
        assert_eq!(state.remediation_action, RemediationAction::Hardlink);
        state.handle_key(key(KeyCode::Char('m')));
        assert_eq!(state.remediation_action, RemediationAction::Recycle);

        // Render confirmation modal on TestBackend
        state.set_report(
            DedupeMode::Exact,
            DuplicateReport {
                root_path: tmp.path().to_string_lossy().into_owned(),
                groups_count: 1,
                groups: vec![DuplicateGroup {
                    id: "g1".into(),
                    size: 256,
                    items: vec![
                        DuplicateItem {
                            path: tmp.path().join("x.bin").to_string_lossy().into_owned(),
                            name: "x.bin".into(),
                            size: 256,
                            is_keeper: true,
                            ..Default::default()
                        },
                        DuplicateItem {
                            path: tmp.path().join("y.bin").to_string_lossy().into_owned(),
                            name: "y.bin".into(),
                            size: 256,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        state.handle_key(key(KeyCode::Char('a')));
        state.handle_key(key(KeyCode::Char('x')));
        assert!(state.confirm_pending.is_some());

        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Confirm Remediation"));
        assert!(screen.contains("[y] Confirm and execute"));
    }

    #[test]
    fn renders_80x24_without_clipping_and_displays_modal_warnings() {
        let tmp = TempDir::new().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let keep = dir_a.join("keep.bin");
        let dup = dir_b.join("dup.bin");
        fs::write(&keep, vec![5u8; 512]).unwrap();
        fs::write(&dup, vec![5u8; 512]).unwrap();

        let snap = scan_temp_dir(&tmp);
        let mut state = AppState::new(snap, DedupeMode::Exact, Arc::new(RealPlatform), None);

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();

        // Tab titles must not contain misleading 1/2/3 numbers.
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let screen_explorer = buffer_text(&terminal);
        assert!(screen_explorer.contains("Explorer"));
        assert!(screen_explorer.contains("Duplicates"));
        assert!(screen_explorer.contains("DSM Bloat Radar"));
        assert!(!screen_explorer.contains("1 Explorer"));
        assert!(!screen_explorer.contains("2 Duplicates"));
        assert!(!screen_explorer.contains("3 DSM Bloat Radar"));
        assert!(screen_explorer.contains("Sort [s]: Size"));

        // Help footer wraps cleanly at 80x24 without clipping.
        state.handle_key(key(KeyCode::Char('?')));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let screen_help = buffer_text(&terminal);
        assert!(screen_help.contains("Space select"));
        assert!(screen_help.contains("execution prompts [y/n]"));

        // Duplicates 2-row toolbar shows both tier tabs and stats/action at 80x24.
        state.set_report(
            DedupeMode::Exact,
            DuplicateReport {
                root_path: tmp.path().to_string_lossy().into_owned(),
                groups_count: 1,
                physical_reclaimable_bytes: 512,
                groups: vec![DuplicateGroup {
                    id: "g1".into(),
                    size: 512,
                    reclaimable_bytes: 512,
                    physical_reclaimable_bytes: 512,
                    items: vec![
                        DuplicateItem {
                            path: keep.to_string_lossy().into_owned(),
                            name: "keep.bin".into(),
                            size: 512,
                            is_keeper: true,
                            ..Default::default()
                        },
                        DuplicateItem {
                            path: dup.to_string_lossy().into_owned(),
                            name: "dup.bin".into(),
                            size: 512,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        state.active_tab = ActiveTab::Duplicates;
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let screen_dup = buffer_text(&terminal);
        assert!(screen_dup.contains("[1 Exact]"));
        assert!(screen_dup.contains("4 Archives"));
        assert!(screen_dup.contains("Groups: 1"));
        assert!(screen_dup.contains("Action [m]: #recycle"));

        // Confirm modal renders pending.plan.warnings.
        state.confirm_pending = Some(PendingConfirmation {
            request: RemediationRequest {
                action: RemediationAction::Delete,
                dry_run: false,
                confirm_permanent: false,
                create_recycle_if_missing: false,
                scan_root: tmp.path().to_string_lossy().into_owned(),
                operations: Vec::new(),
            },
            plan: RemediationPlan {
                action: RemediationAction::Delete,
                apparent_bytes: 512,
                physical_freed_bytes: 512,
                pinned_bytes: 0,
                eligible_count: 1,
                warnings: vec!["Permanent delete cannot be undone.".to_string()],
                items: Vec::new(),
            },
        });
        terminal.draw(|f| render(f, &mut state)).unwrap();
        let screen_modal = buffer_text(&terminal);
        assert!(screen_modal.contains("Warning: Permanent delete cannot be undone."));
    }

    #[test]
    fn list_state_scroll_offset_persists_with_page_home_end_keys() {
        let tmp = TempDir::new().unwrap();
        for i in 0..25 {
            fs::write(tmp.path().join(format!("file_{i:02}.bin")), vec![1u8; 64]).unwrap();
        }
        let snap = scan_temp_dir(&tmp);
        let mut state = AppState::new(snap, DedupeMode::Exact, Arc::new(RealPlatform), None);

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut state)).unwrap();
        assert_eq!(state.explorer_list_state.offset(), 0);

        state.handle_key(key(KeyCode::End));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        assert_eq!(state.explorer_selected, 24);
        assert!(state.explorer_list_state.offset() > 0);

        state.handle_key(key(KeyCode::PageUp));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        assert!(state.explorer_selected < 24);

        state.handle_key(key(KeyCode::Home));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        assert_eq!(state.explorer_selected, 0);
        assert_eq!(state.explorer_list_state.offset(), 0);

        state.handle_key(key(KeyCode::PageDown));
        terminal.draw(|f| render(f, &mut state)).unwrap();
        assert!(state.explorer_selected > 0);
    }

    #[test]
    fn background_duplicate_scan_renders_live_status_and_cancels_on_esc() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.bin"), vec![1u8; 128]).unwrap();
        fs::write(tmp.path().join("b.bin"), vec![1u8; 128]).unwrap();
        let snap = scan_temp_dir(&tmp);
        let mut state = AppState::new(snap, DedupeMode::Exact, Arc::new(RealPlatform), None);

        // Switching to Duplicates starts non-blocking background scan.
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.active_tab, ActiveTab::Duplicates);

        // If still scanning before worker finishes, verify live prompt and Esc cancellation.
        if state.is_scanning() {
            let backend = TestBackend::new(80, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| render(f, &mut state)).unwrap();
            let screen = buffer_text(&terminal);
            assert!(screen.contains("Scanning... (press Esc or q to cancel)"));

            state.handle_key(key(KeyCode::Esc));
            assert!(!state.is_scanning());
            assert_eq!(state.status_message(), "Scan cancelled.");
        }

        // Trigger mode 1 again and poll until completion.
        state.handle_key(key(KeyCode::Char('1')));
        for _ in 0..200 {
            if state.poll_pending_scan() || !state.is_scanning() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!state.is_scanning());
        assert!(state.reports.contains_key(&DedupeMode::Exact));
    }
}
