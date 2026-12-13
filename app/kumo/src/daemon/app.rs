use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

use anyhow::Result;
use ratatui::buffer::Buffer;

use kumo_core::layout::{LayoutTree, SplitDir};
use kumo_core::theme::OwnedTheme;
use kumo_core::Launch;
use kumo_protocol::TabSelector;
use crate::daemon::agents::{self, AgentStatus};
use crate::daemon::alert::AgentToast;
use crate::daemon::pane::{Pane, PtyEvent};
use crate::daemon::pty::Pty;
use crate::daemon::state::{self, SavedState};

use self::tasks::WorkspaceGit;
use self::worktree_removal::WorktreeRemovalOutcome;

#[cfg(unix)]
mod autosave;
mod commands;
#[cfg(unix)]
pub(super) mod server;
mod tasks;
mod worktree_removal;
pub(crate) mod ui;
pub(crate) mod proc;
pub(crate) mod waits;

// The daemon is the only engine: it owns PTYs, the semantic layout tree, and
// per-pane terminal content, and is driven entirely by commands. Every client
// (TUI, desktop, mobile) draws its own chrome.

/// Default pane size until a client requests a real size via `PaneResize`.
const DEFAULT_PANE_DIMS: (u16, u16) = (80, 24);

/// A worktree session just created by `new_worktree_session_ext`.
/// `agent_pane` is the pane an `--agent` was launched into; its readiness is
/// still pending and owned by the caller.
pub(crate) struct CreatedWorktree {
    pub(crate) branch: String,
    pub(crate) agent_pane: Option<u64>,
}

/// Per-pane snapshot bytes from the last `state.json` save, keyed by pane id
/// with the pane's `output_seq` at encode time.
pub(crate) type SnapshotCache = HashMap<u64, (u64, Vec<u8>)>;

struct Tab {
    id: u64,
    /// Name set by the user; `None` derives the label from the focused pane
    /// (see `App::tab_label`).
    custom_name: Option<String>,
    tree: LayoutTree,
    zoom: bool,
}

struct Session {
    id: u64,
    name: String,
    tabs: Vec<Tab>,
    active_tab: usize,
    workspace: PathBuf,
}

impl Session {
    fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }
    /// The pane that defines this session's workspace/project: the first pane
    /// in the first tab, independent of the active tab and focused pane.
    fn project_anchor_pane(&self) -> Option<u64> {
        self.tabs.first()?.tree.pane_ids().first().copied()
    }
    fn pane_count(&self) -> usize {
        self.tabs.iter().map(|t| t.tree.pane_count()).sum()
    }
    fn contains_pane(&self, pid: u64) -> bool {
        self.tabs.iter().any(|t| t.tree.contains(pid))
    }
    fn find_tab_containing(&self, pid: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.tree.contains(pid))
    }
    fn move_tab(&mut self, tab_id: u64, to_index: usize) -> bool {
        let Some(from_index) = self.tabs.iter().position(|tab| tab.id == tab_id) else { return false };
        let to_index = to_index.min(self.tabs.len().saturating_sub(1));
        if from_index == to_index { return false; }
        let active_id = self.tabs.get(self.active_tab).map(|tab| tab.id);
        let tab = self.tabs.remove(from_index);
        self.tabs.insert(to_index, tab);
        if let Some(active_id) = active_id {
            self.active_tab = self.tabs.iter().position(|tab| tab.id == active_id).unwrap_or(0);
        }
        true
    }
}

/// Whether `name` would be read as a tab id or position by
/// `App::tab_index_by_spec`, so a tab carrying it could not be addressed by
/// name.
fn is_tab_selector(name: &str) -> bool {
    !matches!(TabSelector::parse(name), TabSelector::Name(_))
}

/// A restored custom tab name. Saved states up to 0.8 carry the old numeric
/// default names, which would now read as tab ids: those (and empty names)
/// become derived labels again.
fn restored_tab_name(saved: Option<String>) -> Option<String> {
    saved.filter(|name| !name.trim().is_empty() && !is_tab_selector(name))
}

type AiScanResult = (
    Option<crate::daemon::pane::ProcessSnapshot>,
    Vec<(u64, Option<u32>, crate::daemon::pane::ForegroundJob)>,
);

#[allow(dead_code)]
pub struct App {
    sessions: Vec<Session>,
    active: usize,
    panes: HashMap<u64, Pane>,
    events_tx: mpsc::SyncSender<PtyEvent>,
    events_rx: mpsc::Receiver<PtyEvent>,
    shell: String,
    ai: (String, Vec<String>),
    workspace: PathBuf,
    /// Cached git facts (branch, worktree classification) per workspace,
    /// refreshed periodically off the daemon thread.
    git_cache: HashMap<PathBuf, (WorkspaceGit, Instant)>,
    /// When the pane process tree was last scanned for an AI CLI.
    last_ai_scan: Instant,
    /// When the follow-workspace scan last ran (only meaningful in Follow mode).
    last_follow_scan: Instant,
    /// When the agent-status debug log was last written (throttle).
    last_agent_debug: Instant,
    /// When agent status was last recomputed from the terminal buffer (so a
    /// finished, quiet agent falls back to Idle without new output).
    last_status_refresh: Instant,
    /// Cached agent status per AI pane, refreshed during pane rendering.
    agent_status_cache: HashMap<u64, AgentStatus>,
    /// Last observed agent status per AI pane, for lifecycle transition
    /// detection (unlike `agent_status_cache`, never touched by rendering).
    last_agent_status: HashMap<u64, AgentStatus>,
    /// Cached (cpu%, rss KiB) per AI pane, sampled during status refresh so
    /// the sidebar's micro-pill metrics render live values.
    agent_proc_cache: HashMap<u64, (f32, u64)>,
    /// Delta state for per-process CPU sampling.
    proc: proc::ProcSampler,
    /// When the last audible agent alert sounded per pane (cooldown, so a
    /// flickering status does not repeat the beep).
    last_agent_alert: HashMap<u64, Instant>,
    /// Rendered cells of each pane's viewport, blitted back when the pane is
    /// unchanged so the frame loop never re-iterates unchanged terminals.
    pane_cache: HashMap<u64, Buffer>,
    /// Client-requested terminal size per pane (`PaneResize`); the daemon
    /// resizes each pane's PTY + emulator to this. Default 80x24.
    pane_sizes: HashMap<u64, (u16, u16)>,
    quit: bool,
    /// Active theme + its index in the full theme list (built-ins + optional custom).
    theme: OwnedTheme,
    theme_idx: usize,
    /// Startup update banner (top-right), when a newer release exists.
    update_notice: Option<kumo_core::update::UpdateNotice>,
    /// Receives the background update check result.
    update_rx: mpsc::Receiver<Option<kumo_core::update::UpdateNotice>>,
    /// Sender for periodic background update checks (the startup thread uses a
    /// clone; `check_updates` re-spawns after `UPDATE_REFRESH`).
    update_tx: mpsc::Sender<Option<kumo_core::update::UpdateNotice>>,
    /// When the last update check was spawned (throttles periodic re-checks).
    last_update_check: Instant,
    /// Whether a background update check is currently in flight.
    update_check_pending: bool,
    /// Receives background workspace git lookups.
    git_rx: mpsc::Receiver<(PathBuf, WorkspaceGit)>,
    /// Sender for background workspace git lookups.
    git_tx: mpsc::Sender<(PathBuf, WorkspaceGit)>,
    /// Receives background AI CLI scan results (snapshot + pane IDs with their process IDs).
    ai_rx: mpsc::Receiver<AiScanResult>,
    /// Sender for background AI CLI scan jobs.
    ai_tx: mpsc::Sender<AiScanResult>,
    /// Most recent process topology captured by the asynchronous AI scan.
    /// Status metrics use this between scans, so topology can be up to
    /// `AI_SCAN_INTERVAL` old; direct per-PID sampling still runs at the
    /// 500 ms status cadence.
    agent_process_snapshot: Option<crate::daemon::pane::ProcessSnapshot>,
    /// Receives agent lifecycle toasts raised by the status refresh; the
    /// server loop broadcasts them to attached viewers as corner toasts,
    /// falling back to a desktop notification when nobody is watching.
    toast_rx: mpsc::Receiver<AgentToast>,
    /// Sender for agent lifecycle toasts.
    toast_tx: mpsc::Sender<AgentToast>,
    /// Worktree removals running off the daemon loop, keyed by canonical
    /// path; joined before the daemon stops or re-executes.
    worktree_removals: HashMap<PathBuf, std::thread::JoinHandle<()>>,
    /// Receives finished worktree removals with the requesting client id.
    worktree_removal_rx: mpsc::Receiver<(usize, WorktreeRemovalOutcome)>,
    /// Sender for worktree removal workers.
    worktree_removal_tx: mpsc::Sender<(usize, WorktreeRemovalOutcome)>,
    /// Workspaces with pending git lookups.
    pending_git_lookups: HashMap<PathBuf, Instant>,
    /// Whether an AI CLI scan is currently in progress.
    ai_scan_in_progress: bool,
    /// Monotonic version bumped on every layout change (sessions, tree, focus,
    /// branch, workspace). Used to avoid deep `Layout` comparisons and clones.
    layout_version: u64,
    /// Cached `Arc<Layout>` for the current `layout_version`.
    cached_layout: Option<std::sync::Arc<kumo_protocol::Layout>>,
    cached_layout_version: u64,
    /// Live aliases for agent panes (`kumo agent rename`), so scripts can
    /// reference agents by name. Not persisted — ephemeral per daemon.
    agent_aliases: HashMap<u64, String>,
}

/// Foreground TUI loop, used only on non-unix (fallback until daemon parity
/// lands); on unix the daemon drives `App` directly and the thin client renders.
#[cfg_attr(unix, allow(dead_code))]
impl App {
    fn new(launch: Launch) -> Result<App> {
        kumo_core::config::invalidate_cache();
        let shell = kumo_core::config::default_shell();
        // Load user-dir agent-detection rules (bundled defaults otherwise).
        super::agents::reload_agent_rules();
        let (ai_prog, ai_args) = kumo_core::config::ai_command();
        let ai_prog = kumo_core::config::resolve_program(&ai_prog);
        let custom_theme = kumo_core::config::custom_theme();
        let (theme_idx, theme) = kumo_core::theme::selected_theme(
            kumo_core::config::theme_index(),
            custom_theme.as_ref(),
        );
        let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_default();
        let cwd = std::env::current_dir().ok();
        // Workspace for a fresh session: the explicit `kumo new [dir]` arg, else
        // the directory kumo was launched from, else $HOME.
        let workspace = match &launch {
            Launch::New(Some(p)) | Launch::Restore(_, Some(p)) if p.is_dir() => p.clone(),
            _ => cwd.clone().unwrap_or_else(|| home.clone()),
        };

        let (events_tx, events_rx) = mpsc::sync_channel(256);
        let (update_tx, update_rx) = mpsc::channel();
        let (git_tx, git_rx) = mpsc::channel::<(PathBuf, WorkspaceGit)>();
        let (ai_tx, ai_rx) = mpsc::channel::<AiScanResult>();
        let (toast_tx, toast_rx) = mpsc::channel::<AgentToast>();
        let (worktree_removal_tx, worktree_removal_rx) = mpsc::channel();
        let startup_update_tx = update_tx.clone();
        let _ = std::thread::Builder::new()
            .name("kumo-update-check".into())
            .spawn(move || {
                let notice = kumo_core::update::poll_update_notice();
                let _ = startup_update_tx.send(notice);
            });
        let mut app = App {
            sessions: Vec::new(),
            active: 0,
            panes: HashMap::new(),
            events_tx,
            events_rx,
            shell,
            ai: (ai_prog, ai_args),
            workspace,
            git_cache: HashMap::new(),
            last_ai_scan: Instant::now(),
            last_follow_scan: Instant::now(),
            last_agent_debug: Instant::now(),
            last_status_refresh: Instant::now(),
            agent_status_cache: HashMap::new(),
            last_agent_status: HashMap::new(),
            agent_proc_cache: HashMap::new(),
            proc: proc::ProcSampler::default(),
            last_agent_alert: HashMap::new(),
            pane_cache: HashMap::new(),
            pane_sizes: HashMap::new(),
            quit: false,
            theme,
            theme_idx,
            update_notice: None,
            update_rx,
            update_tx,
            last_update_check: Instant::now(),
            update_check_pending: false,
            git_rx,
            git_tx,
            pending_git_lookups: HashMap::new(),
            ai_rx,
            ai_tx,
            agent_process_snapshot: None,
            toast_rx,
            toast_tx,
            worktree_removals: HashMap::new(),
            worktree_removal_rx,
            worktree_removal_tx,
            ai_scan_in_progress: false,
            layout_version: 0,
            cached_layout: None,
            cached_layout_version: 0,
            agent_aliases: HashMap::new(),
        };

        match launch {
            Launch::Auto | Launch::Attach => {
                let state = state::load(&kumo_core::config::state_file())?;
                let restored = state.is_some_and(|state| app.restore(state, kumo_core::config::persistence().resume_agents));
                if !restored {
                    if matches!(launch, Launch::Attach) {
                        anyhow::bail!("no saved state to attach to (start with `kumo` or `kumo new`)");
                    }
                    app.new_session()?;
                }
            }
            Launch::Restore(saved, explicit) => {
                let restored = match state::load(&saved) {
                    Ok(Some(state)) => app.restore(state, kumo_core::config::persistence().resume_agents),
                    Ok(None) => false,
                    Err(e) => {
                        log::warn!("kumo: could not read {}: {e:#}", saved.display());
                        false
                    }
                };
                // `kumo new DIR` started this daemon: the new session joins
                // the restored ones and takes focus.
                match explicit {
                    Some(dir) if dir.is_dir() => app.new_session_in(dir)?,
                    _ if !restored => app.new_session()?,
                    _ => {}
                }
            }
            Launch::New(Some(p)) if p.is_dir() => app.new_session_in(p)?,
            Launch::New(_) => app.new_session()?,
            #[cfg(unix)]
            Launch::Resume(path) => {
                let resumed = match state::load(&path)? {
                    Some(state) => app.resume(state),
                    None => Ok(false),
                };
                // A missing/corrupt resume file (or an unadoptable pane) must
                // never take the daemon down mid-update: fall back to a fresh
                // session so the daemon still comes up.
                match resumed {
                    Ok(true) => {
                        let _ = std::fs::remove_file(&path);
                    }
                    Ok(false) => {
                        log::warn!("kumo: resume had nothing to adopt; starting fresh");
                        let _ = std::fs::remove_file(&path);
                        app.new_session()?;
                    }
                    Err(e) => {
                        log::warn!("kumo: resume failed ({e:#}); starting fresh");
                        let _ = std::fs::remove_file(&path);
                        app.new_session()?;
                    }
                }
            }
            // PTY master adoption is unix-only; the daemon never passes a
            // resume file on other platforms.
            #[cfg(not(unix))]
            Launch::Resume(_) => app.new_session()?,
        }
        Ok(app)
    }

    /// Rebuild sessions and panes from a saved `state.json` (a cold daemon
    /// start after a reboot, logout or crash). Saved pane ids are remapped
    /// to fresh process-local ids. Every pane comes back as a new shell in
    /// its last working directory showing its saved screen; an agent pane
    /// also relaunches its agent with the manifest's `resume` command when
    /// `resume_agents` is set. Restoring is best effort: a pane that cannot
    /// be respawned is dropped from its tab instead of failing the daemon.
    /// Returns whether any session came back.
    fn restore(&mut self, mut state: SavedState, resume_agents: bool) -> bool {
        // Assign a fresh pane id per saved id, consistently across sessions.
        let mut map = std::collections::HashMap::new();
        for session in &state.sessions {
            for tab in &session.tabs {
                let mut ids = Vec::new();
                state::tree_pane_ids(&tab.tree, &mut ids);
                for old in ids {
                    map.entry(old).or_insert_with(Pty::next_pane_id);
                }
            }
        }
        state::remap_pane_ids(&mut state, &map);

        let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/"));
        let (default_cols, default_rows) = DEFAULT_PANE_DIMS;
        let saved_active = state.active;
        let mut active = None;
        for (i, saved) in state.sessions.into_iter().enumerate() {
            let sid = self.next_session_id();
            let mut missing = Vec::new();
            for sp in saved.panes {
                // A deleted directory (a removed worktree, a cleaned temp
                // dir) must not cost the pane: fall back to the workspace.
                let cwd = [&sp.cwd, &saved.workspace, &home]
                    .into_iter()
                    .find(|dir| dir.is_dir())
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from("/"));
                let (cols, rows) = if sp.cols > 0 && sp.rows > 0 { (sp.cols, sp.rows) } else { (default_cols, default_rows) };
                let pane = Pane::restore(sid, sp.id, self.shell.clone(), cwd, cols, rows, sp.snapshot.as_deref(), self.events_tx.clone(), &self.theme);
                let mut pane = match pane {
                    Ok(pane) => pane,
                    Err(e) => {
                        log::warn!("kumo: could not restore pane {}: {e:#}", sp.id);
                        missing.push(sp.id);
                        continue;
                    }
                };
                pane.custom_name = sp.custom_name;
                if let Some(kind) = sp.agent_kind.filter(|_| resume_agents) {
                    if let Some(cmd) = agents::resume_command(&kind) {
                        // Typed into the restored shell, like `agent start`:
                        // if the agent fails to resume, the shell remains.
                        let mut line = cmd.iter().map(|arg| commands::shell_quote_posix(arg)).collect::<Vec<_>>().join(" ");
                        line.push('\r');
                        pane.set_agent_kind(&kind);
                        pane.write(line.as_bytes());
                    }
                }
                if let Some(alias) = sp.agent_alias {
                    self.agent_aliases.insert(sp.id, alias);
                }
                self.pane_sizes.insert(sp.id, (cols, rows));
                self.panes.insert(sp.id, pane);
            }
            let mut tabs = Vec::new();
            for saved_tab in saved.tabs {
                let mut tree = LayoutTree::from_node(state::to_layout_node(&saved_tab.tree), saved_tab.focus);
                for pid in &missing {
                    tree.remove_pane(*pid);
                }
                if tree.pane_count() == 0 {
                    continue;
                }
                if !tree.contains(tree.focus) {
                    if let Some(&first) = tree.pane_ids().first() {
                        tree.focus = first;
                    }
                }
                tabs.push(Tab { id: saved_tab.id, custom_name: restored_tab_name(saved_tab.name), tree, zoom: saved_tab.zoom });
            }
            if tabs.is_empty() {
                continue;
            }
            if i == saved_active {
                active = Some(self.sessions.len());
            }
            let active_tab = saved.active_tab.min(tabs.len() - 1);
            self.sessions.push(Session { id: sid, name: saved.name, tabs, active_tab, workspace: saved.workspace });
        }
        if self.sessions.is_empty() {
            return false;
        }
        self.active = active.unwrap_or(0);
        self.workspace = self.sessions[self.active].workspace.clone();
        self.bump_layout_version();
        true
    }

    /// Rebuild sessions/panes from a resume file (daemon restart for `kumo
    /// update`), adopting each pane's inherited PTY master descriptor. Terminal
    /// screens come back fresh — the live child processes keep running inside
    /// the PTYs. Returns whether any pane/session was actually resumed.
    #[cfg(unix)]
    fn resume(&mut self, mut state: SavedState) -> Result<bool> {
        // Assign a fresh pane id per saved id, consistently across sessions.
        let mut map = std::collections::HashMap::new();
        for session in &state.sessions {
            for tab in &session.tabs {
                let mut ids = Vec::new();
                state::tree_pane_ids(&tab.tree, &mut ids);
                for old in ids {
                    map.entry(old).or_insert_with(Pty::next_pane_id);
                }
            }
        }
        state::remap_pane_ids(&mut state, &map);

        self.panes.clear();
        self.sessions.clear();
        self.agent_aliases.clear();
        let saved_active = state.active;
        for (i, saved) in state.sessions.into_iter().enumerate() {
            let sid = self.next_session_id();
            let mut missing = Vec::new();
            for sp in saved.panes {
                let Some(fd) = sp.master_fd else {
                    missing.push(sp.id);
                    continue;
                };
                let saved_id = sp.id;
                let agent_alias = sp.agent_alias.clone();
                let mut pane = Pane::resume(
                    sid,
                    saved_id,
                    sp.shell,
                    sp.program,
                    sp.cwd.clone(),
                    sp.cols,
                    sp.rows,
                    sp.is_ai,
                    fd as i32,
                    sp.child_pid.map(|p| p as i32),
                    sp.mouse_tracking,
                    sp.snapshot,
                    self.events_tx.clone(),
                    &self.theme,
                )?;
                pane.custom_name = sp.custom_name;
                self.panes.insert(saved_id, pane);
                if let Some(alias) = agent_alias {
                    self.agent_aliases.insert(saved_id, alias);
                }
            }
            let mut tabs = Vec::new();
            for saved_tab in saved.tabs {
                let mut tree = LayoutTree::from_node(state::to_layout_node(&saved_tab.tree), saved_tab.focus);
                for pid in &missing { tree.remove_pane(*pid); }
                if !tree.contains(tree.focus) {
                    if let Some(&first) = tree.pane_ids().first() {
                        tree.focus = first;
                    }
                }
                if tree.pane_count() == 0 {
                    continue;
                }
                tabs.push(Tab { id: saved_tab.id, custom_name: restored_tab_name(saved_tab.name), tree, zoom: saved_tab.zoom });
            }
            if tabs.is_empty() && !self.panes.is_empty() {
                // Should not happen, but keep daemon alive
                continue;
            }
            if tabs.is_empty() {
                continue;
            }
            let active_tab = saved.active_tab.min(tabs.len().saturating_sub(1));
            self.sessions.push(Session { id: sid, name: saved.name, tabs, active_tab, workspace: saved.workspace });
            self.active = i;
        }
        if self.sessions.is_empty() {
            return Ok(false);
        }
        self.active = saved_active.min(self.sessions.len() - 1);
        self.workspace = self.sessions[self.active].workspace.clone();
        self.bump_layout_version();
        Ok(true)
    }

    /// Serialize the current sessions/panes into a resume file, recording each
    /// pane's raw PTY master descriptor + child pid so a restarted daemon can
    /// adopt the live terminals (`kumo update`).
    #[cfg(unix)]
    fn to_resume_state(&self) -> Option<SavedState> {
        self.saved_state(|pid, pane| {
            let snapshot = pane.vt.snapshot_encode();
            if snapshot.is_none() {
                log::warn!("kumo: snapshot encode failed for pane {pid}");
            }
            state::SavedPane {
                master_fd: pane.pty.raw_fd().map(|fd| fd as i64),
                child_pid: pane.pty.process_id().map(|p| p as i64),
                mouse_tracking: pane.has_mouse_reporting(),
                snapshot,
                ..self.saved_pane(pid, pane)
            }
        })
    }

    /// Serialize the sessions for `state.json`, the reboot-recovery file:
    /// no live descriptors, each pane's current working directory, and the
    /// running agent so a cold restore can relaunch it. Snapshots come from
    /// `snapshots`, re-encoded only for panes with output since they were
    /// cached; entries for closed panes are dropped.
    pub(crate) fn to_saved_state(&self, snapshots: &mut SnapshotCache) -> Option<SavedState> {
        snapshots.retain(|pid, _| self.panes.contains_key(pid));
        self.saved_state(|pid, pane| {
            let seq = pane.output_seq();
            let snapshot = match snapshots.get(&pid) {
                Some((cached, bytes)) if *cached == seq => Some(bytes.clone()),
                _ => pane.vt.snapshot_encode().inspect(|bytes| {
                    snapshots.insert(pid, (seq, bytes.clone()));
                }),
            };
            state::SavedPane {
                cwd: pane.detected_cwd().unwrap_or_else(|| pane.cwd.clone()),
                snapshot,
                agent_kind: pane.is_ai_cli().then(|| pane.agent_rule_id().map(crate::daemon::pane::normalize_agent_kind)).flatten(),
                ..self.saved_pane(pid, pane)
            }
        })
    }

    /// The fields of a `SavedPane` both state files share.
    fn saved_pane(&self, pid: u64, pane: &Pane) -> state::SavedPane {
        state::SavedPane {
            id: pid,
            is_ai: pane.is_ai,
            shell: pane.pty.shell.clone(),
            program: pane.program.clone(),
            cwd: pane.cwd.clone(),
            custom_name: pane.custom_name.clone(),
            agent_alias: self.agent_aliases.get(&pid).cloned(),
            master_fd: None,
            child_pid: None,
            cols: pane.pty.cols,
            rows: pane.pty.rows,
            mouse_tracking: false,
            snapshot: None,
            agent_kind: None,
        }
    }

    /// Every session with its tabs and panes, each pane serialized by
    /// `save_pane`. `None` when there is nothing to save.
    fn saved_state(&self, mut save_pane: impl FnMut(u64, &Pane) -> state::SavedPane) -> Option<SavedState> {
        let mut sessions = Vec::new();
        for session in &self.sessions {
            let mut panes = Vec::new();
            for pid in session.tabs.iter().flat_map(|tab| tab.tree.pane_ids()) {
                // A pane id appears in exactly one tab; skip duplicates anyway.
                if panes.iter().any(|p: &state::SavedPane| p.id == pid) {
                    continue;
                }
                if let Some(pane) = self.panes.get(&pid) {
                    panes.push(save_pane(pid, pane));
                }
            }
            let tabs = session.tabs.iter().filter_map(|tab| {
                let root = tab.tree.root.as_ref()?;
                Some(state::SavedTab {
                    id: tab.id,
                    name: tab.custom_name.clone(),
                    zoom: tab.zoom,
                    focus: tab.tree.focus,
                    tree: state::from_layout_node(root),
                })
            }).collect::<Vec<_>>();
            if tabs.is_empty() {
                continue;
            }
            sessions.push(state::SavedSession {
                name: session.name.clone(),
                workspace: session.workspace.clone(),
                active_tab: session.active_tab,
                tabs,
                panes,
            });
        }
        if sessions.is_empty() {
            return None;
        }
        Some(SavedState { version: state::STATE_VERSION, active: self.active, sessions })
    }

    // ----- lifecycle -----

    /// Create a session (used for the initial session at startup).
    fn new_session(&mut self) -> Result<()> {
        self.new_session_with_name(self.default_session_name())
    }

    /// Create a fresh session in `workspace` and focus it. The workspace is the
    /// `kumo new [WORKSPACE]` dir, or (against a running daemon) the client's
    /// cwd sent over the wire; an explicit dir always wins over the
    /// `[terminal] new-cwd` policy.
    fn new_session_in(&mut self, workspace: PathBuf) -> Result<()> {
        self.workspace = self.resolve_workspace(Some(&workspace));
        self.new_session()
    }

    /// Resolve where a session's panes should open, applying the `[terminal]
    /// new-cwd` policy. An explicit directory (CLI arg / client cwd) always
    /// wins; otherwise `Follow`/`Current` use the launch directory, `Home`
    /// uses `$HOME`, and `Fixed(path)` uses the configured path.
    fn resolve_workspace(&self, explicit: Option<&PathBuf>) -> PathBuf {
        if let Some(p) = explicit {
            if p.is_dir() {
                return p.clone();
            }
        }
        match kumo_core::config::new_cwd() {
            kumo_core::config::NewCwd::Follow | kumo_core::config::NewCwd::Current => self.workspace.clone(),
            kumo_core::config::NewCwd::Home => std::env::var("HOME")
                .ok()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| self.workspace.clone()),
            kumo_core::config::NewCwd::Fixed(p) if p.is_dir() => p,
            _ => self.workspace.clone(),
        }
    }

    /// Smallest free `session-N` name (N = 1, 2, ...).
    fn default_session_name(&self) -> String {
        let mut n = 1;
        loop {
            let cand = format!("session-{n}");
            if !self.sessions.iter().any(|s| s.name == cand) {
                return cand;
            }
            n += 1;
        }
    }

    /// Create a session with an explicit name and focus it.
    fn new_session_with_name(&mut self, name: String) -> Result<()> {
        let sid = self.next_session_id();
        let pid = Pty::next_pane_id();
        let workspace = self.resolve_workspace(None);
        let (cols, rows) = DEFAULT_PANE_DIMS;
        let pane = Pane::spawn(
            sid,
            pid,
            self.shell.clone(),
            None,
            Some(workspace.clone()),
            cols,
            rows,
            false,
            self.events_tx.clone(),
            &self.theme,
        )?;
        self.panes.insert(pid, pane);
        let tab = Tab { id: self.next_tab_id(), custom_name: None, tree: LayoutTree::new(pid), zoom: false };
        self.sessions.push(Session { id: sid, name, tabs: vec![tab], active_tab: 0, workspace });
        self.active = self.sessions.len() - 1;
        self.bump_layout_version();
        Ok(())
    }

    /// Create a session with an explicit name and workspace, and focus it. The
    /// workspace is used verbatim (no `new-cwd` policy): this is the shared
    /// tail for worktree sessions, whose path is chosen by git, not kumo.
    fn new_session_in_workspace(&mut self, name: String, workspace: PathBuf) -> Result<()> {
        let name = self.unique_session_name(&name);
        let sid = self.next_session_id();
        let pid = Pty::next_pane_id();
        let (cols, rows) = DEFAULT_PANE_DIMS;
        let pane = Pane::spawn(
            sid,
            pid,
            self.shell.clone(),
            None,
            Some(workspace.clone()),
            cols,
            rows,
            false,
            self.events_tx.clone(),
            &self.theme,
        )?;
        self.panes.insert(pid, pane);
        let tab = Tab { id: self.next_tab_id(), custom_name: None, tree: LayoutTree::new(pid), zoom: false };
        self.sessions.push(Session { id: sid, name, tabs: vec![tab], active_tab: 0, workspace });
        self.active = self.sessions.len() - 1;
        self.bump_layout_version();
        Ok(())
    }

    /// `base` unless a session already uses it, then `base-2`, `base-3`, …
    fn unique_session_name(&self, base: &str) -> String {
        if !self.sessions.iter().any(|s| s.name == base) {
            return base.to_string();
        }
        let mut n = 2;
        loop {
            let cand = format!("{base}-{n}");
            if !self.sessions.iter().any(|s| s.name == cand) {
                return cand;
            }
            n += 1;
        }
    }

    /// Create a git worktree from the repo of the session at `idx` and open a
    /// new session inside it. `branch` is a new branch created from the
    /// current HEAD; the worktree lands at git's default sibling path. Returns
    /// a displayable error (kept in the popup) when the workspace is not a git
    /// repository or git rejects the branch/path.
    fn new_worktree_session(&mut self, idx: usize, branch: &str) -> Result<(), String> {
        self.new_worktree_session_ext(idx, Some(branch), None, None, None, false, None)
            .map(|_| ())
    }

    /// Extended creator for isolated `--ai` worktrees (Orca-aligned naming, no `kumo/` prefix).
    /// `branch_override` is `--branch`, `name_hint` is the Name task name, `from` is `--from`,
    /// `note` is `--note`, `agent` is `--agent`, `is_ai` marks ephemeral checkout.
    #[allow(clippy::too_many_arguments)]
    fn new_worktree_session_ext(
        &mut self,
        idx: usize,
        branch_override: Option<&str>,
        from: Option<&str>,
        note: Option<&str>,
        agent: Option<&str>,
        is_ai: bool,
        name_hint: Option<&str>,
    ) -> Result<CreatedWorktree, String> {
        let Some(session) = self.sessions.get(idx) else {
            return Err("no such session".to_string());
        };
        let Some(root) = kumo_core::worktrees::repo_root(&session.workspace) else {
            return Err(format!("{} is not a git repository", session.workspace.display()));
        };
        // Orca-aligned branch derivation (no `kumo/` prefix)
        let branch = kumo_core::worktrees::derive_branch(name_hint, from, branch_override)?;
        if branch.trim().is_empty() { return Err("branch name cannot be empty".into()); }
        let path = kumo_core::worktrees::worktree_path(&root, &branch);
        if path.exists() {
            return Err(format!("worktree path already exists: {}", path.display()));
        }
        // Resolve --from to a commit-ish (Jira deferred returns Err)
        let resolved_from = if let Some(f) = from.filter(|s| !s.trim().is_empty()) {
            Some(kumo_core::worktrees::resolve_from(&root, f)?)
        } else { None };
        kumo_core::worktrees::add_worktree_from(&root, &path, &branch, resolved_from.as_deref())?;
        // Shared gitignored dirs (symlink / APFS clone)
        let shared = kumo_core::config::worktree_shared_dirs();
        for w in kumo_core::worktrees::wire_shared_dirs(&root, &path, &shared) {
            log::warn!("kumo: {w}");
        }
        for w in kumo_core::worktrees::copy_worktreeinclude(&root, &path) {
            log::warn!("kumo: {w}");
        }
        if let Err(error) = self.new_session_in_workspace(branch.clone(), path.clone()) {
            // `add_worktree_from` creates both the checkout and (for a new
            // branch) the branch before the PTY-backed session is opened. If
            // spawning that first pane fails, roll back both pieces so a
            // retry does not get stuck on a stale checkout or branch.
            let mut cleanup_errors = Vec::new();
            if let Err(cleanup) = kumo_core::worktrees::remove_worktree(&root, &path, true) {
                cleanup_errors.push(format!("worktree removal: {cleanup:#}"));
            }
            if let Err(cleanup) = kumo_core::worktrees::delete_branch(&root, &branch, true) {
                cleanup_errors.push(format!("branch removal: {cleanup:#}"));
            }
            let message = format!("{error:#}");
            if cleanup_errors.is_empty() {
                return Err(message);
            }
            return Err(format!("{message}; cleanup failed: {}", cleanup_errors.join("; ")));
        }
        // Lightweight checkpoint seed
        let _ = kumo_core::worktree_meta::seed(&path, Some(branch.clone()), note.map(|s| s.to_string()), is_ai);
        // Chain agent start into the new pane. The worktree/session remain
        // available for inspection if startup fails, but the failure must be
        // visible to the caller rather than silently looking successful.
        let mut agent_pane = None;
        if let Some(kind) = agent.filter(|s| !s.trim().is_empty()) {
            // New session is the last one after new_session_in_workspace
            let Some(new_sess) = self.sessions.last() else {
                return Err(format!(
                    "created worktree {branch:?} at {} but could not locate its new session for agent {kind:?}",
                    path.display()
                ));
            };
            let pane_id = new_sess.active_tab().tree.focus;
            let sess_name = new_sess.name.clone();
            match self.agent_start(&sess_name, pane_id, kind, &[]) {
                Ok(msg) if msg.starts_with("error:") => {
                    return Err(format!(
                        "created worktree {branch:?} at {} but agent {kind:?} failed to start: {}",
                        path.display(),
                        msg.trim_start_matches("error:").trim()
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "created worktree {branch:?} at {} but agent {kind:?} failed to start: {error:#}",
                        path.display()
                    ));
                }
                Ok(msg) if msg.starts_with("started ") => agent_pane = Some(pane_id),
                Ok(msg) => {
                    return Err(format!(
                        "created worktree {branch:?} at {} but agent {kind:?} failed to start: {msg}",
                        path.display()
                    ));
                }
            }
        }
        Ok(CreatedWorktree { branch, agent_pane })
    }

    /// Open the session already working in `path` (matching the exact path or
    /// its canonicalized form), or create a new one named after `branch` (or
    /// the directory name) with that workspace. Used by the worktree picker.
    pub(super) fn open_session_in_worktree(
        &mut self,
        path: &std::path::Path,
        branch: Option<&str>,
    ) -> Result<()> {
        if let Some(i) = self.session_for_workspace(path) {
            self.active = i;
            self.bump_layout_version();
            return Ok(());
        }
        let name = branch.map(str::to_string).unwrap_or_else(|| {
            path.file_name()
                .map(|b| b.to_string_lossy().into_owned())
                .unwrap_or_else(|| "worktree".to_string())
        });
        self.new_session_in_workspace(name, path.to_path_buf())
    }

    /// Index of the session already using `path` as its workspace, if any.
    fn session_for_workspace(&self, path: &std::path::Path) -> Option<usize> {
        let canon = std::fs::canonicalize(path).ok();
        self.sessions.iter().position(|s| {
            if s.workspace == path {
                return true;
            }
            match (&canon, std::fs::canonicalize(&s.workspace).ok()) {
                (Some(a), Some(b)) => *a == b,
                _ => false,
            }
        })
    }

    fn recover_after_teardown(&mut self, recovery: Option<(String, PathBuf)>, error: String) -> String {
        let Some((name, workspace)) = recovery else { return error };
        match self.new_session_in_workspace(name, workspace) {
            Ok(()) => {
                self.quit = false;
                format!("{error}; session recovered after worktree removal failed")
            }
            Err(recovery_error) => format!("{error}; session recovery failed: {recovery_error:#}"),
        }
    }

    /// Re-apply the config to live state (`kumo reload` / client MENU `reload`).
    /// `shell` and `ai-cmd` are cached at startup, so they refresh here;
    /// `new-cwd` and the `[notifications]` knobs (position / sound /
    /// channels) are read live from the config on each use.
    /// Applies to panes spawned from now on — existing panes keep their PTY.
    /// For themes, the selection (`[theme] name`) and custom palette
    /// (`[theme.custom]`) are live-reloaded: all existing panes are re-colored.
    pub(super) fn reload_config(&mut self) {
        kumo_core::config::invalidate_cache();
        // User-dir agent-detection rules (replaces bundled per agent).
        super::agents::reload_agent_rules();
        let shell = kumo_core::config::default_shell();
        let (ai_prog, ai_args) = kumo_core::config::ai_command();
        let ai_prog = kumo_core::config::resolve_program(&ai_prog);
        self.shell = shell;
        self.ai = (ai_prog, ai_args);
        // Theme live-reload.
        let custom = kumo_core::config::custom_theme();
        let (idx, new_theme) = kumo_core::theme::selected_theme(
            kumo_core::config::theme_index(),
            custom.as_ref(),
        );
        if idx != self.theme_idx || new_theme != self.theme {
            for pane in self.panes.values_mut() {
                pane.apply_theme_owned(&new_theme);
            }
            self.theme = new_theme;
            self.theme_idx = idx;
        }
    }

    pub(super) fn current_themes(&self) -> Vec<OwnedTheme> {
        kumo_core::theme::all_themes(kumo_core::config::custom_theme())
    }

    pub(super) fn active_wire_theme(&self) -> Option<kumo_protocol::WireTheme> {
        // Always advertise the custom theme when it exists, so clients can show
        // the "Custom" entry in the picker even when a built-in is active.
        // When Custom is active we send the live active theme; otherwise we send
        // the stored custom definition.
        if let Some(custom) = kumo_core::config::custom_theme() {
            Some(kumo_core::theme::owned_to_wire(&custom))
        } else if self.theme_idx == kumo_core::theme::THEMES.len() {
            Some(kumo_core::theme::owned_to_wire(&self.theme))
        } else {
            None
        }
    }

    fn next_session_id(&mut self) -> u64 {
        let max = self.sessions.iter().map(|s| s.id).max().unwrap_or(0);
        max + 1
    }

    fn next_tab_id(&self) -> u64 {
        self.sessions.iter().flat_map(|s| s.tabs.iter().map(|t| t.id)).max().unwrap_or(0) + 1
    }

    fn unique_tab_name(&self, session_idx: usize, base: &str) -> String {
        let session = &self.sessions[session_idx];
        let taken = |name: &str| session.tabs.iter().any(|t| t.custom_name.as_deref() == Some(name));
        if !taken(base) {
            return base.to_string();
        }
        let mut n = 2;
        loop {
            let cand = format!("{base}-{n}");
            if !taken(&cand) {
                return cand;
            }
            n += 1;
        }
    }

    /// Resolve a tab selector within session `s_idx`, like pane selectors:
    /// all digits is the stable tab id, `t<N>` the 1-based position shown in
    /// the tab bar, anything else a name (a custom name first, then a derived
    /// label; the first match wins).
    fn tab_index_by_spec(&self, s_idx: usize, spec: &str) -> Option<usize> {
        let tabs = &self.sessions[s_idx].tabs;
        match TabSelector::parse(spec) {
            TabSelector::Id(id) => tabs.iter().position(|t| t.id == id),
            TabSelector::Position(n) => (1..=tabs.len()).contains(&n).then(|| n - 1),
            TabSelector::Name(name) => tabs
                .iter()
                .position(|t| t.custom_name.as_deref() == Some(name))
                .or_else(|| tabs.iter().position(|t| self.tab_label(t) == name)),
        }
    }

    pub(crate) fn new_tab_in_session(&mut self, session_name: &str, name: Option<&str>, workspace: Option<PathBuf>) -> Result<String> {
        let Some(idx) = self.sessions.iter().position(|s| s.name == session_name) else {
            return Ok(format!("error: session_not_found: no session {session_name:?}"));
        };
        let name = name.map(str::trim).filter(|n| !n.is_empty());
        if let Some(name) = name.filter(|n| is_tab_selector(n)) {
            return Ok(format!("error: invalid_argument: tab name {name:?} looks like a tab id or position"));
        }
        if let Some(ws) = workspace.as_ref().filter(|ws| !ws.is_dir()) {
            return Ok(format!("error: invalid_argument: no directory at {}", ws.display()));
        }
        let ws = workspace.unwrap_or_else(|| self.sessions[idx].workspace.clone());
        let custom_name = name.map(|n| self.unique_tab_name(idx, n));
        let sid = self.sessions[idx].id;
        let pid = Pty::next_pane_id();
        let (cols, rows) = DEFAULT_PANE_DIMS;
        let pane = Pane::spawn(sid, pid, self.shell.clone(), None, Some(ws), cols, rows, false, self.events_tx.clone(), &self.theme)?;
        self.panes.insert(pid, pane);
        let tab_id = self.next_tab_id();
        let tab = Tab { id: tab_id, custom_name, tree: LayoutTree::new(pid), zoom: false };
        let label = self.tab_label(&tab);
        self.sessions[idx].tabs.push(tab);
        self.sessions[idx].active_tab = self.sessions[idx].tabs.len() - 1;
        self.bump_layout_version();
        Ok(format!("created tab {label:?} in {session_name:?}"))
    }

    pub(crate) fn close_tab_in_session(&mut self, session_name: &str, tab_spec: Option<&str>) -> Result<String> {
        let Some(s_idx) = self.sessions.iter().position(|s| s.name == session_name) else {
            return Ok(format!("error: session_not_found: no session {session_name:?}"));
        };
        let t_idx = match tab_spec {
            Some(spec) => match self.tab_index_by_spec(s_idx, spec) {
                Some(i) => i,
                None => return Ok(format!("error: tab_not_found: no tab {spec:?} in {session_name:?}")),
            },
            None => self.sessions[s_idx].active_tab,
        };
        if self.sessions[s_idx].tabs.len() <= 1 {
            // last tab: close the whole session (mirrors pane close that empties session)
            self.close_session(s_idx);
            return Ok(format!("closed tab and session {session_name:?}"));
        }
        let tab = self.sessions[s_idx].tabs.remove(t_idx);
        let label = self.tab_label(&tab);
        for pid in tab.tree.pane_ids() {
            let os_pid = self.panes.get(&pid).and_then(|p| p.pty.process_id());
            if let Some(mut pane) = self.panes.remove(&pid) { pane.pty.kill(); }
            self.pane_cache.remove(&pid);
            self.pane_sizes.remove(&pid);
            self.agent_status_cache.remove(&pid);
            self.last_agent_status.remove(&pid);
            self.last_agent_alert.remove(&pid);
            self.agent_proc_cache.remove(&pid);
            self.agent_aliases.remove(&pid);
            if let Some(os_pid) = os_pid { self.proc.forget(os_pid); }
        }
        // fix active_tab
        if t_idx < self.sessions[s_idx].active_tab {
            self.sessions[s_idx].active_tab -= 1;
        } else if t_idx == self.sessions[s_idx].active_tab {
            self.sessions[s_idx].active_tab = self.sessions[s_idx].active_tab.min(self.sessions[s_idx].tabs.len() - 1);
        }
        self.bump_layout_version();
        Ok(format!("closed tab {label:?} in {session_name:?}"))
    }

    pub(crate) fn focus_tab_in_session_named(&mut self, session_name: &str, tab_spec: &str) -> bool {
        let Some(s_idx) = self.sessions.iter().position(|s| s.name == session_name) else { return false };
        if let Some(t_idx) = self.tab_index_by_spec(s_idx, tab_spec) {
            self.sessions[s_idx].active_tab = t_idx;
            self.bump_layout_version();
            return true;
        }
        false
    }

    pub(crate) fn rename_tab_in_session(&mut self, session: &str, tab: &str, new_name: &str) -> Result<String> {
        let Some(s_idx) = self.sessions.iter().position(|s| s.name == session) else {
            return Ok(format!("error: session_not_found: no session {session:?}"));
        };
        let Some(t_idx) = self.tab_index_by_spec(s_idx, tab) else {
            return Ok(format!("error: tab_not_found: no tab {tab:?} in {session:?}"));
        };
        let name = new_name.trim().to_string();
        // An empty name hands the tab back to its derived label.
        if name.is_empty() {
            self.sessions[s_idx].tabs[t_idx].custom_name = None;
            self.bump_layout_version();
            return Ok("tab name reset".to_string());
        }
        if is_tab_selector(&name) {
            return Ok(format!("error: invalid_argument: tab name {name:?} looks like a tab id or position"));
        }
        if self.sessions[s_idx].tabs.iter().enumerate().any(|(i,t)| i!=t_idx && t.custom_name.as_deref()==Some(name.as_str())) {
            return Ok(format!("error: invalid_argument: a tab named '{name}' already exists"));
        }
        self.sessions[s_idx].tabs[t_idx].custom_name = Some(name.clone());
        self.bump_layout_version();
        Ok(format!("renamed tab to {name:?}"))
    }

    pub(crate) fn move_tab_in_session(&mut self, session: &str, tab_id: u64, to_index: usize) -> bool {
        let Some(session_idx) = self.sessions.iter().position(|candidate| candidate.name == session) else { return false };
        if self.sessions[session_idx].move_tab(tab_id, to_index) {
            self.bump_layout_version();
            true
        } else {
            false
        }
    }

    pub(crate) fn cycle_tab_in_session(&mut self, session: &str, delta: isize) -> Result<String> {
        let Some(s_idx) = self.sessions.iter().position(|s| s.name == session) else {
            return Ok(format!("no session {session:?}"));
        };
        let len = self.sessions[s_idx].tabs.len();
        if len < 2 { return Ok(format!("only one tab in {session:?}")); }
        let cur = self.sessions[s_idx].active_tab as isize;
        let next = ((cur + delta).rem_euclid(len as isize)) as usize;
        self.sessions[s_idx].active_tab = next;
        self.bump_layout_version();
        Ok(format!("focused tab {}", self.tab_label(&self.sessions[s_idx].tabs[next])))
    }

    pub(crate) fn jump_tab_in_session(&mut self, session: &str, n: usize) -> Result<String> {
        let Some(s_idx) = self.sessions.iter().position(|s| s.name == session) else {
            return Ok(format!("no session {session:?}"));
        };
        if n == 0 || n > self.sessions[s_idx].tabs.len() {
            return Ok(format!("no tab {n} in {session:?}"));
        }
        self.sessions[s_idx].active_tab = n - 1;
        self.bump_layout_version();
        Ok(format!("focused tab {}", self.tab_label(&self.sessions[s_idx].tabs[n-1])))
    }

    fn bump_layout_version(&mut self) {
        self.layout_version = self.layout_version.wrapping_add(1);
        self.cached_layout = None;
    }

    fn split_active(&mut self, dir: SplitDir, is_ai: bool) -> Result<()> {
        let (focus, sid) = {
            let sess = &self.sessions[self.active];
            (sess.active_tab().tree.focus, sess.id)
        };
        let pid = Pty::next_pane_id();
        let (cols, rows) = self.pane_sizes.get(&focus).copied().unwrap_or(DEFAULT_PANE_DIMS);
        let (program, shell) = if is_ai {
            (Some((self.ai.0.clone(), self.ai.1.clone())), self.shell.clone())
        } else {
            (None, self.shell.clone())
        };
        let pane = Pane::spawn(
            sid,
            pid,
            shell,
            program,
            Some(self.sessions[self.active].workspace.clone()),
            cols,
            rows,
            is_ai,
            self.events_tx.clone(),
            &self.theme,
        )?;
        self.panes.insert(pid, pane);
        let active_tab = self.sessions[self.active].active_tab;
        if !self.sessions[self.active].tabs[active_tab].tree.split(focus, pid, dir) {
            if let Some(mut p) = self.panes.remove(&pid) {
                p.pty.kill();
            }
        } else {
            self.bump_layout_version();
        }
        Ok(())
    }

    fn close_pane(&mut self, pid: u64) {
        let os_pid = self.panes.get(&pid).and_then(|p| p.pty.process_id());
        if let Some(mut pane) = self.panes.remove(&pid) {
            pane.pty.kill();
        }
        self.pane_cache.remove(&pid);
        self.pane_sizes.remove(&pid);
        self.agent_status_cache.remove(&pid);
        self.last_agent_status.remove(&pid);
        self.last_agent_alert.remove(&pid);
        self.agent_proc_cache.remove(&pid);
        self.agent_aliases.remove(&pid);
        if let Some(os_pid) = os_pid {
            self.proc.forget(os_pid);
        }

        let s_idx = self.active;
        let t_idx = self.sessions[s_idx].find_tab_containing(pid).unwrap_or(self.sessions[s_idx].active_tab);
        let empty_tab = self.sessions[s_idx].tabs[t_idx].tree.remove_pane(pid);
        if empty_tab {
            self.sessions[s_idx].tabs.remove(t_idx);
            if self.sessions[s_idx].tabs.is_empty() {
                self.sessions.remove(s_idx);
                if self.sessions.is_empty() {
                    self.quit = true;
                    self.bump_layout_version();
                    return;
                }
                self.active = self.active.min(self.sessions.len() - 1);
                self.bump_layout_version();
                return;
            }
            // adjust active_tab
            if t_idx < self.sessions[s_idx].active_tab {
                self.sessions[s_idx].active_tab -= 1;
            } else if t_idx == self.sessions[s_idx].active_tab {
                self.sessions[s_idx].active_tab = self.sessions[s_idx].active_tab.min(self.sessions[s_idx].tabs.len() - 1);
            } else if self.sessions[s_idx].active_tab >= self.sessions[s_idx].tabs.len() {
                self.sessions[s_idx].active_tab = self.sessions[s_idx].tabs.len() - 1;
            }
        }
        self.bump_layout_version();
    }

    /// Close the session at `idx` and all of its panes.
    fn close_session(&mut self, idx: usize) {
        // Dropping the handles lets the PTY cleanup workers finish detached.
        let _ = self.close_session_with_workers(idx);
    }

    /// Close a session and return its PTY cleanup workers. Joining them is
    /// required before deleting a worktree directory.
    fn close_session_with_workers(&mut self, idx: usize) -> Vec<std::thread::JoinHandle<()>> {
        if self.sessions.get(idx).is_none() {
            return Vec::new();
        }
        let mut cleanup_workers = Vec::new();
        for tab in &self.sessions[idx].tabs {
            for pid in tab.tree.pane_ids() {
                let os_pid = self.panes.get(&pid).and_then(|p| p.pty.process_id());
                if let Some(mut pane) = self.panes.remove(&pid) {
                    cleanup_workers.extend(pane.pty.kill_worker());
                }
                self.pane_cache.remove(&pid);
                self.pane_sizes.remove(&pid);
                self.agent_status_cache.remove(&pid);
                self.last_agent_status.remove(&pid);
                self.last_agent_alert.remove(&pid);
                self.agent_proc_cache.remove(&pid);
                self.agent_aliases.remove(&pid);
                if let Some(os_pid) = os_pid {
                    self.proc.forget(os_pid);
                }
            }
        }
        self.sessions.remove(idx);
        if self.sessions.is_empty() {
            self.quit = true;
            self.bump_layout_version();
            return cleanup_workers;
        }
        if idx <= self.active {
            self.active = self.active.saturating_sub(1);
        }
        self.active = self.active.min(self.sessions.len() - 1);
        self.bump_layout_version();
        cleanup_workers
    }

    /// Remove panes whose child process has exited, collapsing the layout.
    fn poll_exits(&mut self) {
        let mut exited: Vec<u64> = Vec::new();
        for (pid, pane) in self.panes.iter_mut() {
            if !pane.dead && matches!(pane.pty.try_wait(), Ok(Some(_))) {
                pane.dead = true;
                exited.push(*pid);
            }
        }
        for pid in exited {
            if !self.panes.contains_key(&pid) {
                continue;
            }
            let mut idx = None;
            for (i, s) in self.sessions.iter().enumerate() {
                if s.contains_pane(pid) {
                    idx = Some(i);
                    break;
                }
            }
            if let Some(idx) = idx {
                self.close_pane_from_session(idx, pid);
            }
        }
    }

    fn close_pane_from_session(&mut self, idx: usize, pid: u64) {
        let os_pid = self.panes.get(&pid).and_then(|p| p.pty.process_id());
        if let Some(mut pane) = self.panes.remove(&pid) {
            pane.pty.kill();
        }
        self.pane_cache.remove(&pid);
        self.pane_sizes.remove(&pid);
        self.agent_status_cache.remove(&pid);
        self.last_agent_status.remove(&pid);
        self.last_agent_alert.remove(&pid);
        self.agent_proc_cache.remove(&pid);
        self.agent_aliases.remove(&pid);
        if let Some(os_pid) = os_pid {
            self.proc.forget(os_pid);
        }
        let t_idx_opt = self.sessions[idx].find_tab_containing(pid);
        let Some(t_idx) = t_idx_opt else {
            self.bump_layout_version();
            return;
        };
        let empty_tab = self.sessions[idx].tabs[t_idx].tree.remove_pane(pid);
        if empty_tab {
            self.sessions[idx].tabs.remove(t_idx);
            if self.sessions[idx].tabs.is_empty() {
                self.sessions.remove(idx);
                if self.sessions.is_empty() {
                    self.quit = true;
                    self.bump_layout_version();
                    return;
                }
                self.active = self.active.saturating_sub(1).min(self.sessions.len() - 1);
                self.bump_layout_version();
                return;
            }
            if t_idx < self.sessions[idx].active_tab {
                self.sessions[idx].active_tab -= 1;
            } else if t_idx == self.sessions[idx].active_tab {
                self.sessions[idx].active_tab = self.sessions[idx].active_tab.min(self.sessions[idx].tabs.len() - 1);
            }
        }
        self.bump_layout_version();
    }

    // ----- events -----

    fn on_pty_event(&mut self, ev: PtyEvent) {
        let PtyEvent::Output { pane_id, data } = ev;
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.feed(&data);
            // Check if the terminal bell was rung and trigger an alert
            if pane.vt.take_bell_count() > 0 {
                crate::daemon::alert::play(crate::daemon::alert::AlertKind::Finished);
            }
            // Check if there's a clipboard write request (OSC 52)
            if let Some(text) = pane.vt.take_clipboard_text() {
                // Copy to system clipboard using pbcopy on macOS, xclip/xsel on Linux
                #[cfg(target_os = "macos")]
                {
                    use std::io::Write;
                    use std::process::{Command, Stdio};
                    if let Ok(mut child) = Command::new("pbcopy")
                        .stdin(Stdio::piped())
                        .spawn()
                    {
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(text.as_bytes());
                        }
                        let _ = child.wait();
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    use std::io::Write;
                    use std::process::{Command, Stdio};
                    for cmd in ["xclip", "xsel"] {
                        if let Ok(mut child) = Command::new(cmd)
                            .args(["-selection", "clipboard"])
                            .stdin(Stdio::piped())
                            .spawn()
                        {
                            if let Some(mut stdin) = child.stdin.take() {
                                let _ = stdin.write_all(text.as_bytes());
                            }
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn focus_session_named(&mut self, name: &str) -> bool {
        if let Some(i) = self.sessions.iter().position(|s| s.name == name) {
            self.active = i;
            self.bump_layout_version();
            true
        } else {
            false
        }
    }

    /// Focus a specific pane inside a named session (desktop pane click). Also
    /// activates the session and its tab. Returns whether the pane exists in it.
    pub(crate) fn focus_pane_in_session(&mut self, name: &str, pane_id: u64) -> bool {
        let Some(i) = self.sessions.iter().position(|s| s.name == name) else {
            return false;
        };
        let Some(t_idx) = self.sessions[i].find_tab_containing(pane_id) else {
            return false;
        };
        // Clients re-send the current focus on every wheel tick; an unchanged
        // focus must not trigger a layout rebuild and broadcast.
        if self.active == i
            && self.sessions[i].active_tab == t_idx
            && self.sessions[i].tabs[t_idx].tree.focus == pane_id
        {
            return true;
        }
        self.active = i;
        self.sessions[i].active_tab = t_idx;
        self.sessions[i].tabs[t_idx].tree.focus = pane_id;
        self.bump_layout_version();
        true
    }

    /// Whether `pid` is the focused pane of the active session's active tab.
    pub(crate) fn pane_is_focused(&self, pid: u64) -> bool {
        self.sessions
            .get(self.active)
            .is_some_and(|s| s.active_tab().tree.focus == pid)
    }

    /// Position of `pid` in the session → tab → pane hierarchy, as 1-based
    /// indexes: `(session, tab, pane)`. Folds into the composite `s1:t2:p3`
    /// addressing the CLI prints for humans.
    pub(crate) fn pane_position(&self, pid: u64) -> Option<(usize, usize, usize)> {
        for (si, s) in self.sessions.iter().enumerate() {
            for (ti, t) in s.tabs.iter().enumerate() {
                if let Some(pi) = t.tree.pane_ids().into_iter().position(|id| id == pid) {
                    return Some((si + 1, ti + 1, pi + 1));
                }
            }
        }
        None
    }

    /// Short label of the AI CLI running in `pid` (e.g. "opencode"), read from
    /// the cached process scan. Falls back to "AI CLI".
    fn agent_label(&self, pid: u64) -> String {
        if let Some(alias) = self.agent_aliases.get(&pid) {
            return alias.clone();
        }
        self.panes
            .get(&pid)
            .and_then(|p| p.detected_ai_name.clone())
            .map(|name| name.rsplit('/').next().unwrap_or(&name).to_string())
            .unwrap_or_else(|| "AI CLI".to_string())
    }

    fn drop_pane_alias(&mut self, pid: u64) {
        self.agent_aliases.remove(&pid);
    }

    /// Current `AgentStatus` as seen by the daemon (including the `Done` pin).
    pub(crate) fn current_agent_status(&self, pane_id: u64) -> Option<AgentStatus> {
        let pane = self.panes.get(&pane_id)?;
        let raw = if pane.dead || !pane.is_ai_cli() {
            AgentStatus::Idle
        } else {
            pane.agent_status()
        };
        let prev = self.last_agent_status.get(&pane_id).copied();
        let focused = self.pane_is_focused(pane_id);
        Some(crate::daemon::app::tasks::apply_seen(raw, prev, focused))
    }

    /// OS pid of the pane's child, if known.
    pub(crate) fn pane_os_pid(&self, pane_id: u64) -> Option<u32> {
        self.panes.get(&pane_id).and_then(|p| p.pty.process_id())
    }

    /// Observe the process-discovered kind and raw lifecycle state used by an
    /// asynchronous `agent start` readiness waiter. The explicit kind set by
    /// the command is deliberately excluded from the first value: it must not
    /// make a shell appear ready before process discovery sees the agent.
    pub(crate) fn agent_start_observation(&self, pane_id: u64) -> Option<(Option<String>, AgentStatus)> {
        let pane = self.panes.get(&pane_id)?;
        Some((pane.detected_agent_rule_id(), pane.agent_status()))
    }

    /// Text sources for `kumo agent read`.
    pub(crate) fn pane_read_text(&mut self, pane_id: u64, source: kumo_protocol::AgentReadSource) -> Option<String> {
        let pane = self.panes.get_mut(&pane_id)?;
        Some(match source {
            kumo_protocol::AgentReadSource::Visible => pane.vt.screen_text(),
            kumo_protocol::AgentReadSource::Recent => pane.recent_text_tail(16 * 1024),
            kumo_protocol::AgentReadSource::Detection => {
                let snap = crate::daemon::agents::Snapshot::capture(&pane.vt);
                format!("{}\n---form---\n{}\n---footer---\n{}\n---title---\n{}", snap.screen, snap.form, snap.footer, snap.title)
            }
            kumo_protocol::AgentReadSource::Traceback => {
                // Structured traceback: last marked prompt + output block. Falls back
                // to `form` region (text below last horizontal rule) plus visible
                // tail, until OSC 133 semantic markers are piped from vt.
                let snap = crate::daemon::agents::Snapshot::capture(&pane.vt);
                if !snap.form.trim().is_empty() {
                    snap.form
                } else {
                    // Fallback: last 120 rows of screen text
                    pane.vt.bottom_text(120)
                }
            }
        })
    }

    /// Bracketed-paste aware prompt injection. Returns error code on blocked.
    pub(crate) fn agent_prompt_inject(&mut self, pane_id: u64, text: &str) -> Result<(), String> {
        // Check blocked before taking &mut to avoid borrow conflict.
        let is_blocked = {
            let pane = self.panes.get(&pane_id).ok_or_else(|| format!("no pane {pane_id}"))?;
            let live = pane.agent_status();
            let cached = self.agent_status_cache.get(&pane_id).copied();
            live == crate::daemon::agents::AgentStatus::Blocked
                || cached == Some(crate::daemon::agents::AgentStatus::Blocked)
        };
        if is_blocked {
            return Err("agent_blocked".into());
        }
        let pane = self.panes.get_mut(&pane_id).ok_or_else(|| format!("no pane {pane_id}"))?;
        let bracketed = pane.vt.mode_get(crate::daemon::vt::MODE_BRACKETED_PASTE);
        let payload = if bracketed {
            format!("\x1b[200~{}\x1b[201~\r", text)
        } else {
            format!("{}\r", text)
        };
        pane.write(payload.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Restore env vars on drop so tests never leak mutations.
    struct EnvGuard(Vec<(&'static str, Option<String>)>);
    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, value);
            EnvGuard(vec![(key, prev)])
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kumo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn session_project_anchor_ignores_active_tab_and_focus() {
        let mut first_tree = LayoutTree::new(11);
        first_tree.split(11, 12, SplitDir::V);
        first_tree.focus = 12;
        let session = Session {
            id: 1,
            name: "session".into(),
            tabs: vec![
                Tab { id: 1, custom_name: None, tree: first_tree, zoom: false },
                Tab { id: 2, custom_name: None, tree: LayoutTree::new(21), zoom: false },
            ],
            active_tab: 1,
            workspace: PathBuf::from("/tmp/project"),
        };

        assert_eq!(session.project_anchor_pane(), Some(11));
    }

    #[test]
    fn session_tab_move_preserves_active_tab_identity() {
        let mut session = Session {
            id: 1,
            name: "session".into(),
            tabs: vec![
                Tab { id: 1, custom_name: Some("one".into()), tree: LayoutTree::new(11), zoom: false },
                Tab { id: 2, custom_name: Some("two".into()), tree: LayoutTree::new(21), zoom: false },
                Tab { id: 3, custom_name: Some("three".into()), tree: LayoutTree::new(31), zoom: false },
            ],
            active_tab: 1,
            workspace: PathBuf::from("/tmp/project"),
        };

        assert!(session.move_tab(1, 2));
        assert_eq!(session.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(), [2, 3, 1]);
        assert_eq!(session.tabs[session.active_tab].id, 2);
        assert!(!session.move_tab(99, 0));
    }

    #[test]
    fn resolve_workspace_applies_new_cwd_policy() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("ws-cfg");
        let home = scratch("ws-home");
        let work = scratch("ws-work");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();

        let launch = std::env::current_dir().unwrap();
        let app = App::new(Launch::New(None)).unwrap();
        assert_eq!(app.resolve_workspace(None), launch, "follow/current defaults to the launch dir");
        assert_eq!(app.resolve_workspace(Some(&work)), work, "explicit dir always wins");
        drop(app);

        std::fs::write(cfg.join("config.toml"), "[terminal]\nnew-cwd = \"home\"\n").unwrap();
        let app = App::new(Launch::New(None)).unwrap();
        assert_eq!(app.resolve_workspace(None), home, "new-cwd = home resolves to $HOME");
        drop(app);

        std::fs::write(
            cfg.join("config.toml"),
            format!("[terminal]\nnew-cwd = \"fixed\"\nfixed-cwd = \"{}\"\n", work.display()),
        )
        .unwrap();
        let app = App::new(Launch::New(None)).unwrap();
        assert_eq!(app.resolve_workspace(None), work, "new-cwd = fixed resolves to fixed-cwd");
        drop(app);

        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn branch_bookkeeping_forgets_workspaces_without_a_session() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("branch-prune-cfg");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let mut app = App::new(Launch::New(None)).unwrap();
        // A closed session's workspace whose `git` lookup never returned.
        let gone = PathBuf::from("/nonexistent/closed-session");
        let now = Instant::now();
        app.pending_git_lookups.insert(gone.clone(), now);
        app.git_cache.insert(gone.clone(), (WorkspaceGit::default(), now));

        app.refresh_workspace_git();

        assert!(!app.pending_git_lookups.contains_key(&gone), "stale lookup must be forgotten");
        assert!(!app.git_cache.contains_key(&gone));
        let live = app.sessions[0].workspace.clone();
        assert!(app.pending_git_lookups.contains_key(&live), "live workspace lookup is queued");
        drop(app);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn layout_reads_worktree_classification_from_cache() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("layout-git-cfg");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let mut app = App::new(Launch::New(None)).unwrap();
        let ws = app.sessions[0].workspace.clone();

        // Before the background lookup lands the layout must not classify the
        // workspace itself (that would spawn `git` on the daemon thread).
        assert_eq!(app.layout().sessions[0].project_root, None);

        let main = PathBuf::from("/repo/main");
        let git = WorkspaceGit { branch: None, worktree: Some((main.clone(), true)) };
        app.git_tx.send((ws, git)).unwrap();
        app.refresh_workspace_git();
        let layout = app.layout();
        assert_eq!(layout.sessions[0].project_root, Some(main));
        assert!(layout.sessions[0].is_linked_worktree);
        drop(app);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn refocusing_the_focused_pane_keeps_the_layout_version() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("refocus-cfg");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let mut app = App::new(Launch::New(None)).unwrap();
        let name = app.sessions[0].name.clone();
        let focus = app.sessions[0].active_tab().tree.focus;
        let version = app.layout_version;

        assert!(app.focus_pane_in_session(&name, focus));
        assert_eq!(app.layout_version, version, "unchanged focus must not rebuild the layout");
        drop(app);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn tabs_take_their_pane_name_until_renamed_and_resolve_selectors() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("tabname-cfg");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let work = scratch("tabname-work");
        let dir = work.file_name().unwrap().to_string_lossy().into_owned();
        let mut app = App::new(Launch::New(Some(work.clone()))).unwrap();
        let session = app.sessions[0].name.clone();
        app.new_tab_in_session(&session, None, Some(work.clone())).unwrap();
        let labels = |app: &App| app.sessions[0].tabs.iter().map(|t| app.tab_label(t)).collect::<Vec<_>>();
        assert_eq!(labels(&app), [dir.clone(), dir.clone()], "unnamed tabs follow their pane's directory");

        let second = app.sessions[0].tabs[1].id;
        app.rename_tab_in_session(&session, "t2", "build").unwrap();
        assert_eq!(labels(&app), [dir.clone(), "build".to_string()]);
        for selector in ["3", "t1"] {
            let reply = app.rename_tab_in_session(&session, "build", selector).unwrap();
            assert!(reply.starts_with("error: invalid_argument:"), "{reply}");
            assert_eq!(app.tab_label(&app.sessions[0].tabs[1]), "build", "{selector:?} would shadow a tab selector");
        }

        assert!(app.focus_tab_in_session_named(&session, "t1"));
        assert_eq!(app.sessions[0].active_tab, 0);
        assert!(app.focus_tab_in_session_named(&session, &second.to_string()));
        assert_eq!(app.sessions[0].active_tab, 1);
        assert!(app.focus_tab_in_session_named(&session, &dir));
        assert_eq!(app.sessions[0].active_tab, 0, "a derived name resolves to the first match");
        assert!(!app.focus_tab_in_session_named(&session, "t3"));

        app.rename_tab_in_session(&session, &second.to_string(), " ").unwrap();
        assert_eq!(labels(&app), [dir.clone(), dir], "an empty name restores the derived one");
        drop(app);
        for dir in [cfg, work] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn restore_maps_legacy_numeric_tab_names_to_derived_ones() {
        assert_eq!(restored_tab_name(Some("2".into())), None);
        assert_eq!(restored_tab_name(Some(String::new())), None);
        assert_eq!(restored_tab_name(None), None);
        assert_eq!(restored_tab_name(Some("api".into())).as_deref(), Some("api"));

        // The released files really carry those defaults: their default tabs
        // derive their names again, the explicitly named one keeps it.
        for (release, state) in crate::daemon::state::tests::released_resume_fixtures() {
            let names: Vec<_> = state.sessions.into_iter().flat_map(|s| s.tabs).map(|t| restored_tab_name(t.name)).collect();
            assert_eq!(names, [None, Some("second".to_string()), None], "{release}");
        }
    }

    #[test]
    fn reload_config_refreshes_shell_and_ai() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("reload-cfg");
        let home = scratch("reload-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let mut app = App::new(Launch::New(None)).unwrap();
        assert_eq!(app.shell, "/bin/sh");
        assert_ne!(app.ai.0, "/usr/bin/true", "precondition: the ai-cmd is not already the test value");
        std::fs::write(
            cfg.join("config.toml"),
            "ai-cmd = \"/usr/bin/true\"\n[terminal]\nnew-cwd = \"home\"\n",
        )
        .unwrap();
        app.reload_config();
        assert_eq!(app.shell, "/bin/sh", "reload keeps the current shell");
        assert_eq!(app.ai.0, "/usr/bin/true", "reload picks up a new ai-cmd");
        drop(app);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_start_rejects_unknown_kind_and_rename_rejects_shell() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("agent-contract-cfg");
        let home = scratch("agent-contract-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let mut app = App::new(Launch::New(None)).unwrap();
        let session = app.sessions[0].name.clone();
        let pane = app.sessions[0].active_tab().tree.focus;

        let rename = app.agent_rename(&session, pane, "worker").unwrap();
        assert!(rename.starts_with("error: not_an_agent: "), "{rename}");
        let start = app.agent_start(&session, pane, "not-a-loaded-agent", &[]).unwrap();
        assert!(start.starts_with("error: invalid_argument: unknown agent kind"), "{start}");

        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Apply queued PTY output until `pane`'s screen contains `needle`.
    fn wait_for_screen(app: &mut App, pane: u64, needle: &str) -> String {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            while let Ok(ev) = app.events_rx.try_recv() {
                app.on_pty_event(ev);
            }
            let screen = app.panes.get_mut(&pane).map(|p| p.vt.screen_text()).unwrap_or_default();
            if screen.contains(needle) {
                return screen;
            }
            assert!(Instant::now() < deadline, "pane {pane} never showed {needle:?}:\n{screen}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn canonical(path: &std::path::Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn reboot_restore_brings_back_layout_cwd_and_screen() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("reboot-cfg");
        let home = scratch("reboot-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let work = scratch("reboot-work");
        let sub = work.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        let mut app = App::new(Launch::New(Some(work.clone()))).unwrap();
        let session = app.sessions[0].name.clone();
        let first = app.sessions[0].active_tab().tree.focus;
        app.split_in_session(&session, kumo_protocol::SplitDir::Vertical, false).unwrap();
        app.rename_pane_in_session(&session, first, "editor").unwrap();
        app.agent_aliases.insert(first, "keeper".into());
        // `$((1+1))` keeps the typed command line from matching the output.
        let command = format!("cd {} && echo BEFORE_$((1+1))\n", sub.display());
        app.panes.get_mut(&first).unwrap().write(command.as_bytes());
        wait_for_screen(&mut app, first, "BEFORE_2");

        let saved = app.to_saved_state(&mut SnapshotCache::new()).unwrap();
        let file = cfg.join("state.json");
        state::save(&file, &saved).unwrap();
        drop(app);

        let mut restored = App::new(Launch::Restore(file, None)).unwrap();
        assert_eq!(restored.sessions.len(), 1);
        assert_eq!(restored.sessions[0].name, session);
        let panes = restored.sessions[0].active_tab().tree.pane_ids();
        assert_eq!(panes.len(), 2, "the split comes back");
        let editor = *panes.iter().find(|id| restored.panes[id].custom_name.as_deref() == Some("editor")).unwrap();
        assert_eq!(canonical(&restored.panes[&editor].cwd), canonical(&sub), "the shell reopens where it was");
        assert_eq!(restored.agent_aliases.get(&editor).map(String::as_str), Some("keeper"));
        let screen = wait_for_screen(&mut restored, editor, "restored by kumo");
        assert!(screen.contains("BEFORE_2"), "the saved screen is shown above the new shell:\n{screen}");
        drop(restored);
        for dir in [cfg, home, work] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn reboot_restore_is_best_effort_and_resumes_agents() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("reboot-agent-cfg");
        let home = scratch("reboot-agent-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        // A stand-in agent, so the test never launches a real one.
        std::fs::create_dir_all(cfg.join("agent-detection")).unwrap();
        std::fs::write(
            cfg.join("agent-detection/fake-agent.toml"),
            "[agent]\nid = \"fake-agent\"\nresume = [\"printf\", \"RESUMED_%s\", \"ok\"]\n",
        )
        .unwrap();
        crate::daemon::agents::reload_agent_rules();
        let work = scratch("reboot-agent-work");
        let pane = |id: u64, cwd: PathBuf, agent_kind: Option<&str>| state::SavedPane {
            id,
            is_ai: false,
            shell: "/bin/sh".into(),
            program: None,
            cwd,
            custom_name: None,
            agent_alias: None,
            master_fd: None,
            child_pid: None,
            cols: 100,
            rows: 30,
            mouse_tracking: false,
            snapshot: Some(b"not a ghostty snapshot".to_vec()),
            agent_kind: agent_kind.map(str::to_string),
        };
        let saved = SavedState {
            version: state::STATE_VERSION,
            active: 0,
            sessions: vec![state::SavedSession {
                name: "agents".into(),
                workspace: work.clone(),
                active_tab: 0,
                tabs: vec![state::SavedTab {
                    id: 1,
                    name: None,
                    zoom: false,
                    focus: 2,
                    tree: state::SavedNode::Split {
                        id: 9,
                        dir: SplitDir::V,
                        ratio: 0.5,
                        a: Box::new(state::SavedNode::Pane { id: 1 }),
                        b: Box::new(state::SavedNode::Pane { id: 2 }),
                    },
                }],
                panes: vec![pane(1, work.join("deleted-worktree"), None), pane(2, work.clone(), Some("fake-agent"))],
            }],
        };
        let file = cfg.join("state.json");
        state::save(&file, &saved).unwrap();

        // `kumo new DIR` started the daemon: restored sessions plus a new one.
        let fresh = scratch("reboot-agent-fresh");
        let mut app = App::new(Launch::Restore(file.clone(), Some(fresh.clone()))).unwrap();
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.active, 1, "the requested session takes focus");
        assert_eq!(canonical(&app.sessions[1].workspace), canonical(&fresh));
        let restored = app.sessions[0].active_tab().tree.pane_ids();
        assert_eq!(restored.len(), 2);
        let (shell, agent) = (restored[0], restored[1]);
        assert_eq!(canonical(&app.panes[&shell].cwd), canonical(&work), "a missing cwd falls back to the workspace");
        assert_eq!((app.panes[&shell].pty.cols, app.panes[&shell].pty.rows), (100, 30));
        wait_for_screen(&mut app, agent, "RESUMED_ok");
        drop(app);

        // Without `resume-agents`, the agent pane is a plain shell.
        let mut app = App::new(Launch::New(Some(work.clone()))).unwrap();
        app.sessions.clear();
        app.panes.clear();
        assert!(app.restore(state::load(&file).unwrap().unwrap(), false));
        let agent = app.sessions[0].active_tab().tree.pane_ids()[1];
        // Anything typed at restore is echoed before this later marker.
        app.panes.get_mut(&agent).unwrap().write(b"echo MARK_$((1))\n");
        let screen = wait_for_screen(&mut app, agent, "MARK_1");
        assert!(!screen.contains("RESUMED"), "{screen}");
        drop(app);

        // Nothing saved: a cold start opens a fresh session.
        let app = App::new(Launch::Restore(cfg.join("missing.json"), None)).unwrap();
        assert_eq!(app.sessions.len(), 1);
        drop(app);
        for dir in [cfg, home, work, fresh] {
            let _ = std::fs::remove_dir_all(dir);
        }
        crate::daemon::agents::reload_agent_rules();
    }

    /// Remove a worktree inline, as the daemon loop and its worker would.
    fn remove_worktree(
        app: &mut App,
        path: &std::path::Path,
        force: bool,
        repo_hint: Option<&std::path::Path>,
    ) -> Result<String, String> {
        let removal = app.begin_worktree_removal(path, force, repo_hint)?;
        app.finish_worktree_removal(removal.run())
    }

    /// Make a temp git repo on branch `main`. Returns the working tree path.
    fn temp_git_repo() -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("kumo-wt-app-{}-{nonce}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run = |args: &[&str]| {
            assert!(std::process::Command::new("git").args(args).status().unwrap().success(), "{args:?}");
        };
        run(&["init", "-q", "-b", "main", dir.to_str().unwrap()]);
        run(&["-C", dir.to_str().unwrap(), "config", "user.email", "t@t"]);
        run(&["-C", dir.to_str().unwrap(), "config", "user.name", "t"]);
        run(&["-C", dir.to_str().unwrap(), "commit", "-q", "--allow-empty", "-m", "x"]);
        dir
    }

    #[test]
    fn worktree_session_creates_and_reuses() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("wt-app-cfg");
        let home = scratch("wt-app-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let repo = temp_git_repo();
        let mut app = App::new(Launch::New(Some(repo.clone()))).unwrap();
        assert_eq!(app.sessions.len(), 1);

        // The daemon must protect the primary checkout explicitly, even when
        // a caller targets it through the worktree removal API.
        assert!(remove_worktree(&mut app, &repo, false, Some(&repo)).is_err());
        assert_eq!(app.sessions.len(), 1, "main-worktree rejection keeps session alive");

        // Protocol callers may provide a relative path; the daemon resolves
        // it against the target session workspace.
        let session = app.sessions[0].name.clone();
        let current = app
            .worktree_current(&session, Some(std::path::Path::new(".")))
            .unwrap()
            .unwrap();
        assert_eq!(current.path, repo.join("."));

        // Creating a worktree opens a new session in it, named after the branch.
        app.new_worktree_session(0, "feat/test").unwrap();
        assert_eq!(app.sessions.len(), 2, "a worktree creates a new session");
        assert_eq!(app.active, 1, "the new worktree session is focused");
        assert_eq!(app.sessions[1].name, "feat/test");
        let wt_path = app.sessions[1].workspace.clone();
        assert!(wt_path.to_string_lossy().ends_with("feat-test"), "sibling path: {wt_path:?}");

        // A Git lock makes removal fail after PTY teardown. Reopen the
        // associated session even when it is not the active one.
        app.active = 0;
        let lock_status = std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "worktree", "lock", "--reason", "test lock", wt_path.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(lock_status.success());
        let removal = remove_worktree(&mut app, &wt_path, false, Some(&repo));
        assert!(removal.is_err());
        assert!(!app.quit, "recovered active session keeps daemon alive");
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.sessions[1].name, "feat/test");
        assert_eq!(app.active, 1, "the recovered inactive session is usable and focused");
        let unlock_status = std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "worktree", "unlock", wt_path.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(unlock_status.success());

        // Re-opening the same worktree reuses the existing session instead of
        // duplicating it, and refocuses it from any other session.
        app.open_session_in_worktree(&wt_path, Some("feat/test")).unwrap();
        assert_eq!(app.sessions.len(), 2, "reuse, not duplicate");
        assert_eq!(app.active, 1);

        // A rejected removal must preserve the live workspace and its panes.
        std::fs::write(wt_path.join("untracked.txt"), "unfinished work").unwrap();
        let pane_id = app.sessions[1].active_tab().tree.focus;
        assert!(remove_worktree(&mut app, &wt_path, false, Some(&repo)).is_err());
        assert_eq!(app.sessions.len(), 2);
        assert!(app.panes.contains_key(&pane_id));
        assert!(wt_path.join("untracked.txt").exists());
        remove_worktree(&mut app, &wt_path, true, Some(&repo)).unwrap();
        assert_eq!(app.sessions.len(), 1);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn safe_removal_preserves_unmerged_branch_and_reports_head() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("wt-preserve-cfg");
        let home = scratch("wt-preserve-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let repo = temp_git_repo();
        let mut app = App::new(Launch::New(Some(repo.clone()))).unwrap();
        app.new_worktree_session(0, "feat/preserve").unwrap();
        let wt_path = app.sessions[1].workspace.clone();
        std::fs::write(wt_path.join("committed.txt"), "keep this commit").unwrap();
        let status = std::process::Command::new("git")
            .args(["-C", wt_path.to_str().unwrap(), "add", "committed.txt"])
            .status()
            .unwrap();
        assert!(status.success());
        let status = std::process::Command::new("git")
            .args(["-C", wt_path.to_str().unwrap(), "commit", "-q", "-m", "preserve"])
            .status()
            .unwrap();
        assert!(status.success());
        let head = kumo_core::worktrees::branch_head(&repo, "feat/preserve").unwrap();

        let msg = remove_worktree(&mut app, &wt_path, false, Some(&repo)).unwrap();
        assert!(msg.contains("branch \"feat/preserve\" preserved"));
        assert!(msg.contains(&head));
        assert!(!wt_path.exists());
        let status = std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "show-ref", "--verify", "--quiet", "refs/heads/feat/preserve"])
            .status()
            .unwrap();
        assert!(status.success(), "unmerged branch remains available for review");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn worktree_session_with_agent_accepts_successful_start() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("wt-agent-cfg");
        let home = scratch("wt-agent-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let repo = temp_git_repo();
        let mut app = App::new(Launch::New(Some(repo.clone()))).unwrap();

        let result = app.new_worktree_session_ext(
            0,
            Some("feat/codex"),
            None,
            None,
            Some("codex"),
            true,
            None,
        );

        let created = result.unwrap();
        assert_eq!(created.branch, "feat/codex");
        let pane = created.agent_pane.expect("the agent was launched into the new session's pane");
        assert!(app.sessions[1].contains_pane(pane));
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(
            std::fs::canonicalize(&app.sessions[1].workspace).unwrap(),
            std::fs::canonicalize(kumo_core::worktrees::worktree_path(&repo, "feat/codex"))
                .unwrap()
        );

        let wt_path = app.sessions[1].workspace.clone();
        remove_worktree(&mut app, &wt_path, true, Some(&repo)).unwrap();
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn background_worktree_removal_rejects_duplicates_until_finished() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("wt-bg-cfg");
        let home = scratch("wt-bg-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let repo = temp_git_repo();
        let mut app = App::new(Launch::New(Some(repo.clone()))).unwrap();
        app.new_worktree_session(0, "feat/bg").unwrap();
        let wt_path = app.sessions[1].workspace.clone();

        let removal = app.begin_worktree_removal(&wt_path, false, Some(&repo)).unwrap();
        assert_eq!(app.sessions.len(), 1, "the session closes before the checkout is deleted");
        app.spawn_worktree_removal(7, removal);
        let duplicate = app.begin_worktree_removal(&wt_path, false, Some(&repo));
        assert!(duplicate.err().is_some_and(|e| e.contains("already being removed")));

        let (client_id, outcome) = app.worktree_removal_rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        assert_eq!(client_id, 7);
        let message = app.finish_worktree_removal(outcome).unwrap();
        assert!(message.starts_with("removed worktree"), "{message}");
        assert!(!wt_path.exists());
        assert!(app.worktree_removals.is_empty());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn failed_worktree_session_rolls_back_checkout_and_branch() {
        let _lock = kumo_core::config::TEST_ENV_LOCK.lock().unwrap();
        let cfg = scratch("wt-rollback-cfg");
        let home = scratch("wt-rollback-home");
        let _guards = (
            EnvGuard::set("KUMO_CONFIG_DIR", &cfg.to_string_lossy()),
            EnvGuard::set("HOME", &home.to_string_lossy()),
            EnvGuard::set("KUMO_NO_UPDATE", "1"),
        );
        std::fs::write(cfg.join("config"), "shell = /bin/sh\n").unwrap();
        let repo = temp_git_repo();
        let mut app = App::new(Launch::New(Some(repo.clone()))).unwrap();
        app.shell = "/definitely/missing-kumo-shell".to_string();

        let result = app.new_worktree_session(0, "feat/rollback");
        assert!(result.is_err(), "invalid shell must prevent session creation");
        assert_eq!(app.sessions.len(), 1, "failed creation must not add a session");

        let path = kumo_core::worktrees::worktree_path(&repo, "feat/rollback");
        assert!(!path.exists(), "failed creation must remove its checkout");
        let branch = std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "show-ref", "--verify", "--quiet", "refs/heads/feat/rollback"])
            .status()
            .unwrap();
        assert!(!branch.success(), "failed creation must remove its new branch");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&home);
    }
}
