//! Ratatui event loop, background telemetry worker, recording/replay, and input handling.

pub mod format;
mod render;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::config::{ThemeName, UserConfig};
use crate::process_control::{load_process_details, terminate_process, ProcessDetails};
use crate::telemetry::{prepare_processes, DataCollector, MetricsSnapshot, ProcessInfo};
use crate::ui::format::ThemePalette;

const HISTORY_LIMIT: usize = 240;
const CAPTURE_LIMIT: usize = 300;
const CAPTURE_BYTE_BUDGET: usize = 64 * 1024 * 1024;
const SAMPLER_QUEUE_BOUND: usize = 4;
const NOTICE_TTL: Duration = Duration::from_secs(4);
const PET_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelFocus {
    Proc,
    Cpu,
    Mem,
    Sys,
    Net,
    Disk,
    Gpu,
    Conns,
}

impl PanelFocus {
    const ORDER: [PanelFocus; 8] = [
        PanelFocus::Proc,
        PanelFocus::Cpu,
        PanelFocus::Mem,
        PanelFocus::Sys,
        PanelFocus::Net,
        PanelFocus::Disk,
        PanelFocus::Gpu,
        PanelFocus::Conns,
    ];

    fn next(self) -> Self {
        let pos = Self::ORDER.iter().position(|&p| p == self).unwrap_or(0);
        Self::ORDER[(pos + 1) % Self::ORDER.len()]
    }

    fn prev(self) -> Self {
        let pos = Self::ORDER.iter().position(|&p| p == self).unwrap_or(0);
        Self::ORDER[(pos + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }
}

pub enum ModalState {
    None,
    Help {
        scroll: u16,
    },
    ProcDetails {
        pid: i32,
        result: Result<ProcessDetails, String>,
        scroll: u16,
    },
    Terminate {
        pid: i32,
        name: String,
        uid: Option<u32>,
        start_time: Option<u64>,
        confirm_selected: bool,
    },
}

pub struct AppState {
    pub proc_path: PathBuf,
    pub refresh_interval: f64,
    pub show_pet: bool,
    pub theme: ThemeName,
    pub pet_tick: u64,
    pub focus: PanelFocus,
    pub scrolls: HashMap<PanelFocus, u16>,
    pub sort_key: &'static str,
    pub tree_view: bool,
    pub proc_filter: String,
    pub filter_active: bool,
    pub paused: bool,
    pub recording: bool,
    pub capture_limit: usize,
    pub capture_bytes: usize,
    pub capture: Vec<(SystemTime, MetricsSnapshot)>,
    pub replay_index: Option<usize>,
    pub last_replay_step: Instant,
    pub snapshot: Option<MetricsSnapshot>,
    pub last_sample_time: Option<SystemTime>,
    pub sample_error: String,
    pub displayed_procs: Vec<ProcessInfo>,
    pub proc_selected_row: usize,
    pub selected_pid: Option<i32>,
    pub cpu_history: VecDeque<f64>,
    pub net_down_history: VecDeque<f64>,
    pub net_up_history: VecDeque<f64>,
    pub net_max_speed: f64,
    pub modal: ModalState,
    pub notice: Option<(String, bool, Instant)>,
    pub should_quit: bool,
}

impl AppState {
    fn new(proc_path: PathBuf, config: &UserConfig) -> Self {
        Self {
            proc_path,
            refresh_interval: config.refresh_interval,
            show_pet: config.show_pet,
            theme: config.theme,
            pet_tick: 0,
            focus: PanelFocus::Proc,
            scrolls: HashMap::new(),
            sort_key: config.sort_key,
            tree_view: config.tree_view,
            proc_filter: String::new(),
            filter_active: false,
            paused: false,
            recording: false,
            capture_limit: CAPTURE_LIMIT,
            capture_bytes: 0,
            capture: Vec::new(),
            replay_index: None,
            last_replay_step: Instant::now(),
            snapshot: None,
            last_sample_time: None,
            sample_error: String::new(),
            displayed_procs: Vec::new(),
            proc_selected_row: 0,
            selected_pid: None,
            cpu_history: VecDeque::with_capacity(HISTORY_LIMIT),
            net_down_history: VecDeque::with_capacity(HISTORY_LIMIT),
            net_up_history: VecDeque::with_capacity(HISTORY_LIMIT),
            net_max_speed: 1024.0,
            modal: ModalState::None,
            notice: None,
            should_quit: false,
        }
    }

    pub fn palette(&self) -> ThemePalette {
        ThemePalette::for_theme(self.theme)
    }

    pub fn panel_scroll(&self, panel: PanelFocus) -> u16 {
        self.scrolls.get(&panel).copied().unwrap_or(0)
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.notice = Some((msg.into(), is_error, Instant::now()));
    }

    fn clear_graphs(&mut self) {
        self.cpu_history.clear();
        self.net_down_history.clear();
        self.net_up_history.clear();
        self.net_max_speed = 1024.0;
    }

    fn push_graph_sample(&mut self, snap: &MetricsSnapshot) {
        if self.cpu_history.len() == HISTORY_LIMIT {
            self.cpu_history.pop_front();
        }
        self.cpu_history.push_back(snap.cpu.total);

        if self.net_down_history.len() == HISTORY_LIMIT {
            self.net_down_history.pop_front();
        }
        self.net_down_history.push_back(snap.net.down);

        if self.net_up_history.len() == HISTORY_LIMIT {
            self.net_up_history.pop_front();
        }
        self.net_up_history.push_back(snap.net.up);

        let max_d = self
            .net_down_history
            .iter()
            .copied()
            .fold(1024.0f64, f64::max);
        let max_u = self
            .net_up_history
            .iter()
            .copied()
            .fold(1024.0f64, f64::max);
        self.net_max_speed = max_d.max(max_u);
    }

    fn apply_snapshot(&mut self, snap: MetricsSnapshot, sampled_at: SystemTime) {
        self.push_graph_sample(&snap);
        self.snapshot = Some(snap);
        self.last_sample_time = Some(sampled_at);
        self.sample_error.clear();
        self.refresh_processes();
    }

    fn refresh_processes(&mut self) {
        let Some(ref snap) = self.snapshot else {
            self.displayed_procs.clear();
            self.proc_selected_row = 0;
            self.selected_pid = None;
            return;
        };
        let prev_pid = self.selected_pid;
        let procs = prepare_processes(
            &snap.procs,
            self.sort_key,
            &self.proc_filter,
            self.tree_view,
            None,
        );
        self.displayed_procs = procs;
        if self.displayed_procs.is_empty() {
            self.proc_selected_row = 0;
            self.selected_pid = None;
            return;
        }
        if let Some(pid) = prev_pid {
            if let Some(pos) = self.displayed_procs.iter().position(|p| p.pid == pid) {
                self.proc_selected_row = pos;
                return;
            }
        }
        self.proc_selected_row = self.proc_selected_row.min(self.displayed_procs.len() - 1);
        self.selected_pid = self
            .displayed_procs
            .get(self.proc_selected_row)
            .map(|p| p.pid);
    }

    fn show_replay(&mut self, target_index: usize) {
        if self.capture.is_empty() {
            return;
        }
        let idx = target_index.min(self.capture.len() - 1);
        self.replay_index = Some(idx);
        if idx == self.capture.len() - 1 {
            self.paused = true;
        }
        self.clear_graphs();
        let prefix_start = idx.saturating_sub(HISTORY_LIMIT - 1);
        for i in prefix_start..idx {
            let snap = self.capture[i].1.clone();
            self.push_graph_sample(&snap);
        }
        let (ts, snap) = self.capture[idx].clone();
        self.apply_snapshot(snap, ts);
        self.last_replay_step = Instant::now();
    }

    fn move_selection(&mut self, delta: isize) {
        if self.focus == PanelFocus::Proc {
            if self.displayed_procs.is_empty() {
                return;
            }
            let max_row = self.displayed_procs.len() - 1;
            let next =
                (self.proc_selected_row as isize + delta).clamp(0, max_row as isize) as usize;
            self.proc_selected_row = next;
            self.selected_pid = self.displayed_procs.get(next).map(|p| p.pid);
        } else {
            let cur = self.panel_scroll(self.focus) as isize;
            let next = (cur + delta).max(0) as u16;
            self.scrolls.insert(self.focus, next);
        }
    }
}

struct SamplerControl {
    paused: bool,
    stopped: bool,
    generation: u64,
    wake_now: bool,
}

fn estimate_snapshot_bytes(snap: &MetricsSnapshot) -> usize {
    let procs_bytes: usize = snap
        .procs
        .iter()
        .map(|p| {
            std::mem::size_of::<ProcessInfo>() + p.name.len() + p.username.len() + p.cmdline.len()
        })
        .sum();
    procs_bytes + 4096
}

fn spawn_sampler(
    refresh_interval: f64,
    control: Arc<(Mutex<SamplerControl>, Condvar)>,
) -> (Receiver<(u64, MetricsSnapshot)>, thread::JoinHandle<()>) {
    // Bounded channel prevents unbounded memory growth if the terminal blocks.
    let (tx, rx) = mpsc::sync_channel(SAMPLER_QUEUE_BOUND);
    let handle = thread::Builder::new()
        .name("tui-telemetry-sampler".to_string())
        .spawn(move || {
            let mut collector = DataCollector::new();
            let interval = Duration::from_secs_f64(refresh_interval);
            loop {
                let gen = {
                    let (lock, cvar) = &*control;
                    let mut ctrl = lock.lock().unwrap();
                    while !ctrl.stopped && ctrl.paused {
                        ctrl = cvar.wait(ctrl).unwrap();
                    }
                    if ctrl.stopped {
                        break;
                    }
                    ctrl.wake_now = false;
                    ctrl.generation
                };

                let snap = collector.sample_snapshot(refresh_interval, None, false);
                match tx.try_send((gen, snap)) {
                    Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }

                let (lock, cvar) = &*control;
                let ctrl = lock.lock().unwrap();
                if ctrl.stopped {
                    break;
                }
                if !ctrl.wake_now {
                    let _ = cvar.wait_timeout(ctrl, interval);
                }
            }
        })
        .expect("failed to spawn TUI sampler thread");
    (rx, handle)
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, DisableMouseCapture);
    let _ = write!(stdout, "\x1b[?25h");
    let _ = stdout.flush();
}

pub fn run_tui(config: UserConfig, desktop: bool, startup_notice: Option<String>) -> i32 {
    let result = run_tui_inner(config, startup_notice);
    match result {
        Ok(()) => 0,
        Err(err) => {
            restore_terminal();
            eprintln!(
                "Cooler btop could not start.\n{err}\n\
                 Report reproducible failures at https://github.com/l0ee/cooler-btop/issues"
            );
            if desktop && unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
                eprintln!("Press Enter to close this window.");
                let mut line = String::new();
                let _ = io::stdin().read_line(&mut line);
            }
            1
        }
    }
}

fn run_tui_inner(config: UserConfig, startup_notice: Option<String>) -> Result<(), String> {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));

    enable_raw_mode().map_err(|e| format!("failed to enable raw terminal mode: {e}"))?;
    let mut stdout = io::stdout();
    if let Err(e) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
        let _ = disable_raw_mode();
        return Err(format!("failed to initialize alternate screen: {e}"));
    }

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).map_err(|e| {
        restore_terminal();
        format!("failed to create terminal backend: {e}")
    })?;

    let proc_path =
        PathBuf::from(std::env::var("HOST_PROC").unwrap_or_else(|_| "/proc".to_string()));
    let refresh_interval = config.refresh_interval;
    let mut app = AppState::new(proc_path, &config);
    if let Some(msg) = startup_notice {
        app.set_notice(msg, true);
    }
    let control = Arc::new((
        Mutex::new(SamplerControl {
            paused: false,
            stopped: false,
            generation: 0,
            wake_now: true,
        }),
        Condvar::new(),
    ));
    let (rx, sampler_handle) = spawn_sampler(refresh_interval, Arc::clone(&control));

    let mut dirty = true;
    let mut last_pet = Instant::now();

    while !app.should_quit {
        // Drain available snapshots from background worker.
        while let Ok((gen, snap)) = rx.try_recv() {
            let current_gen = control.0.lock().unwrap().generation;
            if gen != current_gen || app.paused || app.replay_index.is_some() {
                continue;
            }
            let now = SystemTime::now();
            if app.recording {
                let est = estimate_snapshot_bytes(&snap);
                if app.capture_bytes.saturating_add(est) > CAPTURE_BYTE_BUDGET {
                    app.recording = false;
                    app.set_notice("Recording memory budget reached. Press e to replay.", false);
                } else {
                    app.capture_bytes = app.capture_bytes.saturating_add(est);
                    app.capture.push((now, snap.clone()));
                    if app.capture.len() >= app.capture_limit {
                        app.recording = false;
                        app.set_notice("Recording full. Press e to replay.", false);
                    }
                }
            }
            app.apply_snapshot(snap, now);
            dirty = true;
        }

        // Advance replay playback if unpaused.
        if let Some(ridx) = app.replay_index {
            if !app.paused
                && app.last_replay_step.elapsed() >= Duration::from_secs_f64(app.refresh_interval)
            {
                app.show_replay(ridx + 1);
                dirty = true;
            }
        }

        // Animate pet at ~300ms intervals when enabled & unpaused.
        if app.show_pet && !app.paused && last_pet.elapsed() >= PET_INTERVAL {
            let high_cpu = app
                .snapshot
                .as_ref()
                .map(|s| s.cpu.total >= 50.0)
                .unwrap_or(false);
            app.pet_tick = app.pet_tick.wrapping_add(if high_cpu { 2 } else { 1 });
            last_pet = Instant::now();
            dirty = true;
        }

        // Expire transient notifications.
        if let Some((_, _, shown_at)) = app.notice {
            if shown_at.elapsed() >= NOTICE_TTL {
                app.notice = None;
                dirty = true;
            }
        }

        if dirty {
            terminal
                .draw(|f| render::render_app(f, &app))
                .map_err(|e| format!("terminal draw failed: {e}"))?;
            dirty = false;
        }

        // Sleep on terminal events up to 50ms for crisp input with minimal idle CPU.
        if event::poll(Duration::from_millis(50)).map_err(|e| format!("event poll failed: {e}"))? {
            match event::read().map_err(|e| format!("event read failed: {e}"))? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, &control, key);
                    dirty = true;
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        app.move_selection(-3);
                        dirty = true;
                    }
                    MouseEventKind::ScrollDown => {
                        app.move_selection(3);
                        dirty = true;
                    }
                    _ => {}
                },
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }
    }

    // Signal sampler to stop cleanly.
    {
        let (lock, cvar) = &*control;
        let mut ctrl = lock.lock().unwrap();
        ctrl.stopped = true;
        cvar.notify_all();
    }
    let _ = sampler_handle.join();
    restore_terminal();
    Ok(())
}

fn sync_sampler(control: &Arc<(Mutex<SamplerControl>, Condvar)>, paused: bool, bump_gen: bool) {
    let (lock, cvar) = &**control;
    let mut ctrl = lock.lock().unwrap();
    ctrl.paused = paused;
    if bump_gen {
        ctrl.generation = ctrl.generation.wrapping_add(1);
    }
    if !paused {
        ctrl.wake_now = true;
    }
    cvar.notify_all();
}

fn handle_key(app: &mut AppState, control: &Arc<(Mutex<SamplerControl>, Condvar)>, key: KeyEvent) {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    // 1. Handle modal dialogs first.
    match &mut app.modal {
        ModalState::Help { scroll } => {
            match key.code {
                KeyCode::Esc | KeyCode::Char('h') | KeyCode::Enter | KeyCode::Char('q') => {
                    app.modal = ModalState::None;
                }
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                _ => {}
            }
            return;
        }
        ModalState::ProcDetails { scroll, .. } => {
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    app.modal = ModalState::None;
                }
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                _ => {}
            }
            return;
        }
        ModalState::Terminate {
            pid,
            uid,
            start_time,
            confirm_selected,
            ..
        } => {
            match key.code {
                KeyCode::Esc => {
                    app.modal = ModalState::None;
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    *confirm_selected = !*confirm_selected;
                }
                KeyCode::Enter => {
                    let confirmed = *confirm_selected;
                    let target_pid = *pid;
                    let target_uid = *uid;
                    let target_start = *start_time;
                    app.modal = ModalState::None;
                    if confirmed && app.replay_index.is_none() && app.last_sample_time.is_some() {
                        match terminate_process(
                            &app.proc_path,
                            target_pid,
                            target_uid,
                            target_start,
                        ) {
                            Ok(()) => {
                                app.set_notice(format!("Sent SIGTERM to PID {target_pid}"), false)
                            }
                            Err(msg) => app.set_notice(msg, true),
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        ModalState::None => {}
    }

    // 2. Handle active filter input bar.
    if app.filter_active {
        match key.code {
            KeyCode::Enter => {
                app.filter_active = false;
                app.focus = PanelFocus::Proc;
            }
            KeyCode::Esc => {
                app.filter_active = false;
                app.proc_filter.clear();
                app.refresh_processes();
                app.focus = PanelFocus::Proc;
            }
            KeyCode::Backspace => {
                app.proc_filter.pop();
                app.refresh_processes();
            }
            KeyCode::Char(c) if app.proc_filter.len() < 256 => {
                app.proc_filter.push(c);
                app.refresh_processes();
            }
            _ => {}
        }
        return;
    }

    // 3. Normal dashboard keybindings.
    match key.code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::Char('h') => app.modal = ModalState::Help { scroll: 0 },
        KeyCode::Char('p') | KeyCode::Char(' ') => {
            app.paused = !app.paused;
            let pause_sampler = app.paused || app.replay_index.is_some();
            sync_sampler(control, pause_sampler, true);
        }
        KeyCode::Char('r') => {
            if app.replay_index.is_some() {
                app.set_notice(
                    "Press l to return to live monitoring before recording.",
                    false,
                );
                return;
            }
            app.recording = !app.recording;
            if app.recording {
                app.capture.clear();
                app.capture_bytes = 0;
                sync_sampler(control, app.paused, true);
                app.set_notice(
                    "Recording started (up to 300 samples). r stops; e replays.",
                    false,
                );
            } else {
                app.set_notice(
                    format!("Recording stopped ({} samples).", app.capture.len()),
                    false,
                );
            }
        }
        KeyCode::Char('e') => {
            if app.capture.is_empty() {
                app.set_notice("No recorded samples. Press r to start recording.", false);
                return;
            }
            app.recording = false;
            app.paused = false;
            sync_sampler(control, true, true);
            app.show_replay(0);
        }
        KeyCode::Char('[') => {
            if let Some(ridx) = app.replay_index {
                app.paused = true;
                app.show_replay(ridx.saturating_sub(1));
            }
        }
        KeyCode::Char(']') => {
            if let Some(ridx) = app.replay_index {
                app.paused = true;
                app.show_replay(ridx + 1);
            }
        }
        KeyCode::Char('l') => {
            if app.replay_index.is_some() {
                app.replay_index = None;
                app.paused = false;
                app.clear_graphs();
                app.last_sample_time = None;
                sync_sampler(control, false, true);
            }
        }
        KeyCode::Char('f') | KeyCode::Char('/') => {
            app.filter_active = true;
            app.focus = PanelFocus::Proc;
        }
        KeyCode::Esc => {
            if !app.proc_filter.is_empty() {
                app.proc_filter.clear();
                app.refresh_processes();
            }
            app.focus = PanelFocus::Proc;
        }
        KeyCode::Char('c') => {
            app.sort_key = "cpu_percent";
            app.refresh_processes();
        }
        KeyCode::Char('m') => {
            app.sort_key = "memory_percent";
            app.refresh_processes();
        }
        KeyCode::Char('t') => {
            app.tree_view = !app.tree_view;
            app.refresh_processes();
        }
        KeyCode::Char('T') => {
            app.theme = app.theme.next();
            app.set_notice(format!("Theme: {}", app.theme.display_name()), false);
        }
        KeyCode::Char('g') => {
            app.focus = PanelFocus::Proc;
        }
        KeyCode::Tab => {
            app.focus = app.focus.next();
        }
        KeyCode::BackTab => {
            app.focus = app.focus.prev();
        }
        KeyCode::Up => app.move_selection(-1),
        KeyCode::Down => app.move_selection(1),
        KeyCode::PageUp => app.move_selection(-10),
        KeyCode::PageDown => app.move_selection(10),
        KeyCode::Home => {
            if app.focus == PanelFocus::Proc {
                app.proc_selected_row = 0;
                app.selected_pid = app.displayed_procs.first().map(|p| p.pid);
            } else {
                app.scrolls.insert(app.focus, 0);
            }
        }
        KeyCode::Enter => {
            if app.focus == PanelFocus::Proc {
                if app.replay_index.is_some() || app.last_sample_time.is_none() {
                    app.set_notice(
                        "Live process inspection is unavailable during replay.",
                        false,
                    );
                    return;
                }
                let Some(proc) = app.displayed_procs.get(app.proc_selected_row).cloned() else {
                    return;
                };
                let total_mem = app.snapshot.as_ref().map(|s| s.mem.mem.total).unwrap_or(0);
                let result = load_process_details(
                    &app.proc_path,
                    proc.pid,
                    proc.uid,
                    proc.start_time,
                    total_mem,
                );
                app.modal = ModalState::ProcDetails {
                    pid: proc.pid,
                    result,
                    scroll: 0,
                };
            }
        }
        KeyCode::Char('k') => {
            if app.replay_index.is_some() || app.last_sample_time.is_none() {
                app.set_notice("Process termination requires a live sample.", false);
                return;
            }
            if app.focus != PanelFocus::Proc {
                app.set_notice("Select a process with a positive PID first.", false);
                return;
            }
            let Some(proc) = app.displayed_procs.get(app.proc_selected_row).cloned() else {
                app.set_notice("Select a process with a positive PID first.", false);
                return;
            };
            let my_pid = std::process::id() as i32;
            let my_uid = unsafe { libc::getuid() };
            if proc.pid == 1 || proc.pid == my_pid {
                app.set_notice("Cooler btop will not terminate PID 1 or itself.", true);
                return;
            }
            if proc.uid != Some(my_uid) || proc.start_time.is_none() {
                app.set_notice(
                    "Only verified processes owned by your user can be terminated.",
                    true,
                );
                return;
            }
            app.modal = ModalState::Terminate {
                pid: proc.pid,
                name: proc.name,
                uid: proc.uid,
                start_time: proc.start_time,
                confirm_selected: false,
            };
        }
        _ => {}
    }
}
