// Background-collection framework for interactive TUI modules.
//
// Each module is split into a `Collector` (owns data, runs in a worker thread,
// produces a `Snapshot` published via `Versioned`) and a `View` (owns UI state,
// runs in the UI thread, renders from the latest `Snapshot` on demand).
//
// The `BackgroundRunner` spawns one worker thread that collects the homepage
// plus the currently active module on a fixed cadence, publishing versioned
// snapshots. The UI thread polls for version changes and redraws only when
// something changed (version-gated on-demand redraw), so a slow collect
// (e.g. home > 1s) never blocks rendering.

use std::any::Any;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, Terminal, backend::CrosstermBackend, layout::Rect};

use super::app_runner::AppRunner;
use super::event_loop::{AppEvent, EventLoop};
use super::{ModuleAction, MonitorModule, RenderCtx};

/// A versioned, atomically-swappable snapshot shared between the worker
/// (producer) and the UI thread (consumer). Publishing bumps a monotonic
/// version counter; the UI thread only reads the version to decide whether a
/// redraw is needed, and clones the `Arc` out of the inner slot so it never
/// holds a lock while rendering.
pub struct Versioned<T> {
    inner: Arc<(AtomicU64, Mutex<Arc<T>>)>,
}

impl<T> Clone for Versioned<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Versioned<T> {
    pub fn new(value: T) -> Self {
        Self {
            inner: Arc::new((AtomicU64::new(1), Mutex::new(Arc::new(value)))),
        }
    }

    /// Publish a new snapshot and bump the version.
    pub fn publish(&self, value: T) {
        *self.inner.1.lock().unwrap() = Arc::new(value);
        self.inner.0.fetch_add(1, Ordering::SeqCst);
    }

    /// Current version (monotonic).
    pub fn version(&self) -> u64 {
        self.inner.0.load(Ordering::SeqCst)
    }

    /// Cheap clone of the current snapshot (`Arc` clone, no data copy).
    pub fn get(&self) -> Arc<T> {
        self.inner.1.lock().unwrap().clone()
    }
}

/// Data side of a module: owns collected state, runs in the worker thread.
pub trait Collector: Send {
    type Snapshot: Send + Sync + 'static;

    fn name(&self) -> &str;

    /// Collect one cycle and produce the next snapshot.
    fn collect(&mut self) -> Result<Self::Snapshot>;

    /// Apply a UI-issued command that affects collection (e.g. sort/filter).
    /// Default: ignore. Commands are module-specific and type-erased.
    fn apply_command(&mut self, _cmd: Box<dyn Any + Send>) {}

    /// Cooperative collection with CPU yielding support (daemon mode).
    /// Default: just calls `collect()` (no intermediate yields).
    /// Override for modules with expensive /proc traversals.
    fn collect_cooperative(&mut self, _yield_fn: &mut dyn FnMut()) -> Result<Self::Snapshot> {
        self.collect()
    }

    /// Serialize a snapshot for daemon recording. Default: not recordable.
    /// Override in modules that participate in daemon recording/replay.
    fn snapshot_bytes(&self, _snap: &Self::Snapshot) -> Option<Vec<u8>> {
        None
    }

    /// Deserialize a recorded snapshot for replay. Default: not restorable.
    /// Returns `Some(snapshot)` if the module supports replay, else `None`.
    fn restore_snapshot(&self, _data: &[u8]) -> Result<Option<Self::Snapshot>> {
        Ok(None)
    }
}

/// UI side of a module: owns interaction state, runs in the UI thread.
pub trait View: Send {
    type Snapshot: Send + Sync + 'static;

    fn render(&self, snap: &Self::Snapshot, frame: &mut Frame, area: Rect, ctx: RenderCtx);
    /// `snap` may be `None` before the first successful collect (the worker
    /// publishes the real snapshot on a later tick). Global keys such as quit
    /// must still work in that case.
    fn handle_key(&mut self, snap: Option<&Self::Snapshot>, key: KeyEvent) -> ModuleAction;
}

// ---- Type-erased interfaces used internally by the runner ----

trait DynCollector: Send {
    fn collect(&mut self) -> Result<Arc<dyn Any + Send + Sync>>;
    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        let _ = cmd;
    }
}

trait DynView: Send {
    fn render(
        &self,
        snap: Arc<dyn Any + Send + Sync>,
        frame: &mut Frame,
        area: Rect,
        ctx: RenderCtx,
    );
    fn handle_key(&mut self, snap: Arc<dyn Any + Send + Sync>, key: KeyEvent) -> ModuleAction;
}

struct NativeCollector<C, S> {
    inner: C,
    _s: std::marker::PhantomData<S>,
}

impl<C, S> DynCollector for NativeCollector<C, S>
where
    C: Collector<Snapshot = S> + 'static,
    S: Send + Sync + 'static,
{
    fn collect(&mut self) -> Result<Arc<dyn Any + Send + Sync>> {
        let snap = self.inner.collect()?;
        Ok(Arc::new(snap))
    }
    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        self.inner.apply_command(cmd);
    }
}

struct NativeView<V, S> {
    inner: V,
    _s: std::marker::PhantomData<S>,
}

impl<V, S> DynView for NativeView<V, S>
where
    V: View<Snapshot = S> + 'static,
    S: Send + Sync + 'static,
{
    fn render(
        &self,
        snap: Arc<dyn Any + Send + Sync>,
        frame: &mut Frame,
        area: Rect,
        ctx: RenderCtx,
    ) {
        // The snapshot may still be the placeholder if the first collect failed
        // (e.g. transient fd pressure). Skip rather than abort; the worker
        // republishes a real snapshot on its next tick.
        if let Ok(s) = snap.downcast::<S>() {
            self.inner.render(&s, frame, area, ctx);
        }
    }
    fn handle_key(&mut self, snap: Arc<dyn Any + Send + Sync>, key: KeyEvent) -> ModuleAction {
        let arc = snap.downcast::<S>().ok();
        self.inner.handle_key(arc.as_deref(), key)
    }
}

/// Lazy wrapper for a native `Collector`+`View` pair, constructed on first
/// `collect()` (i.e. when the module becomes active). This avoids eagerly
/// opening every sub-module's file descriptors at startup, which would exhaust
/// the process fd limit (e.g. ulimit -n 1024) before the homepage can collect.
struct LazyState<C, V> {
    factory: Option<Box<dyn FnOnce() -> (C, V, Receiver<Box<dyn Any + Send>>) + Send>>,
    collector: Option<C>,
    cmd_rx: Option<Receiver<Box<dyn Any + Send>>>,
    view: Option<V>,
}

struct LazyNativeCollector<C, V, S> {
    slot: Arc<Mutex<LazyState<C, V>>>,
    _s: PhantomData<S>,
}

impl<C, V, S> DynCollector for LazyNativeCollector<C, V, S>
where
    C: Collector<Snapshot = S>,
    V: View<Snapshot = S>,
    S: Send + Sync + 'static,
{
    fn collect(&mut self) -> Result<Arc<dyn Any + Send + Sync>> {
        let mut slot = self.slot.lock().unwrap();
        if let Some(f) = slot.factory.take() {
            let (c, v, rx) = f();
            slot.collector = Some(c);
            slot.cmd_rx = Some(rx);
            slot.view = Some(v);
        }
        let pending: Vec<Box<dyn Any + Send>> = if let Some(rx) = &slot.cmd_rx {
            std::iter::from_fn(|| rx.try_recv().ok()).collect()
        } else {
            Vec::new()
        };
        for cmd in pending {
            if let Some(c) = slot.collector.as_mut() {
                c.apply_command(cmd);
            }
        }
        let snap = slot
            .collector
            .as_mut()
            .expect("lazy collector not built")
            .collect()?;
        Ok(Arc::new(snap))
    }
}

struct LazyNativeView<C, V, S> {
    slot: Arc<Mutex<LazyState<C, V>>>,
    _s: PhantomData<(C, V, S)>,
}

impl<C, V, S> DynView for LazyNativeView<C, V, S>
where
    C: Collector<Snapshot = S>,
    V: View<Snapshot = S>,
    S: Send + Sync + 'static,
{
    fn render(
        &self,
        snap: Arc<dyn Any + Send + Sync>,
        frame: &mut Frame,
        area: Rect,
        ctx: RenderCtx,
    ) {
        let slot = self.slot.lock().unwrap();
        if let (Some(v), Ok(s)) = (slot.view.as_ref(), snap.downcast::<S>()) {
            v.render(&s, frame, area, ctx);
        }
    }
    fn handle_key(&mut self, snap: Arc<dyn Any + Send + Sync>, key: KeyEvent) -> ModuleAction {
        let mut slot = self.slot.lock().unwrap();
        let arc = snap.downcast::<S>().ok();
        if let (Some(v), Some(s)) = (slot.view.as_mut(), arc.as_deref()) {
            v.handle_key(Some(s), key)
        } else {
            ModuleAction::None
        }
    }
}

// ---- Runner-side bookkeeping ----

struct ModuleEntry {
    view: Arc<RwLock<Box<dyn DynView>>>,
    snapshot: Arc<Versioned<Arc<dyn Any + Send + Sync>>>,
    version: Arc<AtomicU64>,
}

struct WorkerCollector {
    collector: Box<dyn DynCollector>,
    snapshot: Arc<Versioned<Arc<dyn Any + Send + Sync>>>,
    version: Arc<AtomicU64>,
    cmd_rx: Receiver<Box<dyn Any + Send>>,
}

/// Application runner that drives modules with background collection.
pub struct BackgroundRunner {
    tick: Duration,
    entries: Vec<ModuleEntry>,
    launch_map: HashMap<String, usize>,
    homepage_mode: bool,
    home_index: usize,
    active: Arc<AtomicUsize>,
    worker_collectors: Vec<WorkerCollector>,
    worker: Option<JoinHandle<()>>,
    running: Arc<AtomicBool>,
}

impl BackgroundRunner {
    pub fn new(tick_ms: u64) -> Self {
        Self {
            tick: Duration::from_millis(tick_ms),
            entries: Vec::new(),
            launch_map: HashMap::new(),
            homepage_mode: false,
            home_index: 0,
            active: Arc::new(AtomicUsize::new(0)),
            worker_collectors: Vec::new(),
            worker: None,
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Enable homepage mode: the first registered module is the homepage and
    /// can launch other registered modules by name (via `LaunchModule`).
    pub fn set_homepage_mode(&mut self, enabled: bool) {
        self.homepage_mode = enabled;
    }

    /// Register a native (backgrounded) module with its command receiver.
    /// `view` must already hold the matching `Sender` to emit collection commands.
    pub fn add_native<C, V, S>(
        &mut self,
        collector: C,
        view: V,
        cmd_rx: Receiver<Box<dyn Any + Send>>,
    ) where
        C: Collector<Snapshot = S> + 'static,
        V: View<Snapshot = S> + 'static,
        S: Send + Sync + 'static,
    {
        let snapshot: Arc<Versioned<Arc<dyn Any + Send + Sync>>> =
            Arc::new(Versioned::new(Arc::new(())));
        let version = Arc::new(AtomicU64::new(0));

        let dc: Box<dyn DynCollector> = Box::new(NativeCollector {
            inner: collector,
            _s: std::marker::PhantomData,
        });
        let dv: Arc<RwLock<Box<dyn DynView>>> = Arc::new(RwLock::new(Box::new(NativeView {
            inner: view,
            _s: std::marker::PhantomData,
        })));

        let idx = self.entries.len();
        self.entries.push(ModuleEntry {
            view: dv,
            snapshot: snapshot.clone(),
            version: version.clone(),
        });
        self.worker_collectors.push(WorkerCollector {
            collector: dc,
            snapshot,
            version,
            cmd_rx,
        });
        if idx == 0 {
            self.home_index = 0;
        }
    }

    /// Register a native module under `name`, constructed lazily from `factory`
    /// on first collect (i.e. when launched from the homepage). The factory
    /// returns the collector, view, and command receiver (the matching sender
    /// must already be held by the view). Lazy construction keeps startup fd
    /// usage low (otherwise 12 modules exhaust ulimit -n 1024).
    pub fn add_submodule<C, V, S, F>(&mut self, name: &str, factory: F)
    where
        C: Collector<Snapshot = S> + 'static,
        V: View<Snapshot = S> + 'static,
        S: Send + Sync + 'static,
        F: FnOnce() -> (C, V, Receiver<Box<dyn Any + Send>>) + Send + 'static,
    {
        let slot: Arc<Mutex<LazyState<C, V>>> = Arc::new(Mutex::new(LazyState {
            factory: Some(Box::new(factory)),
            collector: None,
            cmd_rx: None,
            view: None,
        }));
        let dc: Box<dyn DynCollector> = Box::new(LazyNativeCollector {
            slot: slot.clone(),
            _s: PhantomData,
        });
        let dv: Arc<RwLock<Box<dyn DynView>>> = Arc::new(RwLock::new(Box::new(LazyNativeView {
            slot,
            _s: PhantomData,
        })));

        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let snapshot: Arc<Versioned<Arc<dyn Any + Send + Sync>>> =
            Arc::new(Versioned::new(Arc::new(())));
        let version = Arc::new(AtomicU64::new(0));

        let idx = self.entries.len();
        self.entries.push(ModuleEntry {
            view: dv,
            snapshot: snapshot.clone(),
            version: version.clone(),
        });
        self.worker_collectors.push(WorkerCollector {
            collector: dc,
            snapshot,
            version,
            cmd_rx,
        });
        self.launch_map.insert(name.to_lowercase(), idx);
    }

    /// Run the application (takes over the terminal until quit).
    pub fn run(&mut self) -> Result<()> {
        AppRunner::check_tty_available()?;

        use crossterm::{
            execute,
            terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
        };
        use std::io;

        terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;

        // Initial collect sweep so the first painted frame already has data
        // (otherwise a slow homepage would leave a blank screen for one tick).
        for wc in &mut self.worker_collectors {
            while let Ok(cmd) = wc.cmd_rx.try_recv() {
                wc.collector.apply_command(cmd);
            }
            if let Ok(snap) = wc.collector.collect() {
                wc.snapshot.publish(snap);
                wc.version.fetch_add(1, Ordering::SeqCst);
            }
        }

        self.running.store(true, Ordering::SeqCst);
        let worker = spawn_worker(
            std::mem::take(&mut self.worker_collectors),
            self.tick,
            self.running.clone(),
            self.home_index,
            self.active.clone(),
        );
        self.worker = Some(worker);

        let result = self.ui_loop(&mut terminal);

        // Restore terminal (always).
        terminal::disable_raw_mode()?;
        execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
        terminal.show_cursor()?;

        self.running.store(false, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        result
    }

    fn ui_loop(&self, terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> Result<()> {
        // Short poll interval: catches key/resize promptly and checks versions.
        let mut event_loop = EventLoop::new(Duration::from_millis(50));
        let mut last_version: Vec<u64> = vec![0; self.entries.len()];
        let mut active = self.home_index;
        let mut running = true;

        // Track the active module so the worker only collects it + homepage.
        self.active.store(active, Ordering::SeqCst);

        // Initial draw.
        self.draw(terminal, active, &mut last_version)?;

        while running {
            match event_loop.next()? {
                AppEvent::Tick => {
                    let v = self.entries[active].version.load(Ordering::SeqCst);
                    if v != last_version[active] {
                        self.draw(terminal, active, &mut last_version)?;
                    }
                }
                AppEvent::Key(key) => {
                    let action = self.handle_key(active, key);
                    match action {
                        ModuleAction::Quit => running = false,
                        ModuleAction::Redraw => {
                            self.draw(terminal, active, &mut last_version)?;
                        }
                        ModuleAction::LaunchModule(name) => {
                            if let Some(&idx) = self.launch_map.get(&name.to_lowercase()) {
                                active = idx;
                                self.active.store(idx, Ordering::SeqCst);
                                self.draw(terminal, active, &mut last_version)?;
                            }
                        }
                        ModuleAction::BackToHome => {
                            active = self.home_index;
                            self.active.store(self.home_index, Ordering::SeqCst);
                            self.draw(terminal, active, &mut last_version)?;
                        }
                        ModuleAction::SwitchTab(idx) => {
                            if idx < self.entries.len() {
                                active = idx;
                                self.active.store(idx, Ordering::SeqCst);
                                self.draw(terminal, active, &mut last_version)?;
                            }
                        }
                        ModuleAction::None => {}
                    }
                }
                AppEvent::Resize(_, _) => {
                    self.draw(terminal, active, &mut last_version)?;
                }
            }
        }
        Ok(())
    }

    fn handle_key(&self, active: usize, key: KeyEvent) -> ModuleAction {
        // Global Ctrl+C quits.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return ModuleAction::Quit;
        }

        // Tab switching by number / function keys (skip in homepage mode,
        // where the homepage consumes those keys for its own shortcuts).
        if !self.homepage_mode && self.entries.len() > 1 {
            match key.code {
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let idx = (c as usize) - ('1' as usize);
                    if idx < self.entries.len() {
                        return ModuleAction::SwitchTab(idx);
                    }
                }
                KeyCode::F(n) if (1..=9).contains(&n) => {
                    let idx = (n as usize) - 1;
                    if idx < self.entries.len() {
                        return ModuleAction::SwitchTab(idx);
                    }
                }
                _ => {}
            }
        }

        let snap = (*self.entries[active].snapshot.get()).clone();
        let mut view = self.entries[active].view.write().unwrap();
        // `q` is settled after the view has had the key, not before: a
        // module in a text-entry mode consumes every character, and a
        // pre-emptive `q` would quit mid-edit. The homepage remapping below
        // then turns that Quit into BackToHome, as it does for a module that
        // handles `q` itself.
        let action = view.handle_key(snap, key).or_quit_on_q(key);

        // In homepage mode a launched sub-module never exits the whole app:
        // a "quit" action (e.g. `q` or Esc in the base list) returns to the
        // home page, and Esc/Backspace the view left unhandled (None) does
        // too. Sub-states such as irq's detail/help/cpu-input consume Esc
        // themselves and return Redraw, which we honour so the user can step
        // back out of them instead of being thrown to the home page (which
        // would leave the sub-module stuck in a stale sub-state on re-entry).
        if self.homepage_mode && active != self.home_index {
            match action {
                ModuleAction::Quit => return ModuleAction::BackToHome,
                ModuleAction::None
                    if key.code == KeyCode::Esc || key.code == KeyCode::Backspace =>
                {
                    return ModuleAction::BackToHome;
                }
                _ => {}
            }
        }

        action
    }

    fn draw(
        &self,
        terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        active: usize,
        last_version: &mut [u64],
    ) -> Result<()> {
        terminal.draw(|frame| {
            let area = frame.area();
            let entry = &self.entries[active];
            // `entry.snapshot.get()` yields `Arc<Arc<dyn Any + Send + Sync>>`;
            // clone the inner `Arc<dyn Any>` so the view can `Arc::downcast` it.
            let snap = (*entry.snapshot.get()).clone();
            let view = entry.view.read().unwrap();
            // BackgroundRunner draws no shared hint bar, so the active view
            // owns the footer (homepage state bar, detail help footer, ...).
            view.render(snap, frame, area, RenderCtx::VIEW_OWNS_FOOTER);
        })?;
        last_version[active] = self.entries[active].version.load(Ordering::SeqCst);
        Ok(())
    }
}

fn spawn_worker(
    mut collectors: Vec<WorkerCollector>,
    tick: Duration,
    running: Arc<AtomicBool>,
    home_index: usize,
    active: Arc<AtomicUsize>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while running.load(Ordering::SeqCst) {
            let start = Instant::now();
            let active_idx = active.load(Ordering::SeqCst);
            for (idx, wc) in collectors.iter_mut().enumerate() {
                if idx != home_index && idx != active_idx {
                    continue;
                }
                while let Ok(cmd) = wc.cmd_rx.try_recv() {
                    wc.collector.apply_command(cmd);
                }
                if let Ok(snap) = wc.collector.collect() {
                    wc.snapshot.publish(snap);
                    wc.version.fetch_add(1, Ordering::SeqCst);
                }
            }
            let elapsed = start.elapsed();
            if elapsed < tick {
                thread::sleep(tick - elapsed);
            }
        }
    })
}

// ---- Bridge adapter: Collector + View → MonitorModule ----

/// Bridge adapter that wraps a native `Collector` + `View` pair as a
/// `MonitorModule`, so the same module implementation serves all three
/// consumption paths — the backgrounded home page (`add_native`), standalone
/// subcommands (`AppRunner`), and daemon recording/replay.
///
/// Runs single-threaded (standalone/daemon): commands emitted by the view
/// during `handle_key` are drained and applied to the collector immediately, so
/// the next `collect` observes them — mirroring the cross-thread `mpsc` path
/// used by `BackgroundRunner`.
pub struct ModuleAdapter<C, V>
where
    C: Collector,
{
    collector: C,
    view: V,
    last: Option<Arc<C::Snapshot>>,
    cmd_rx: Receiver<Box<dyn Any + Send>>,
}

impl<C, V> ModuleAdapter<C, V>
where
    C: Collector,
    V: View,
{
    /// Build an adapter from a collector + view + command receiver.
    /// The matching `Sender` must already be held by `view` (the view emits
    /// collection-affecting commands through it).
    pub fn new(collector: C, view: V, cmd_rx: Receiver<Box<dyn Any + Send>>) -> Self {
        Self {
            collector,
            view,
            last: None,
            cmd_rx,
        }
    }

    fn drain_commands(&mut self) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.collector.apply_command(cmd);
        }
    }
}

impl<C, V> MonitorModule for ModuleAdapter<C, V>
where
    C: Collector,
    V: View<Snapshot = C::Snapshot>,
{
    fn name(&self) -> &str {
        self.collector.name()
    }

    fn collect(&mut self) -> Result<()> {
        self.drain_commands();
        let snap = self.collector.collect()?;
        self.last = Some(Arc::new(snap));
        Ok(())
    }

    fn render(&self, frame: &mut Frame, area: Rect, ctx: RenderCtx) {
        if let Some(snap) = &self.last {
            self.view.render(snap, frame, area, ctx);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> ModuleAction {
        let snap = self.last.clone();
        let action = self.view.handle_key(snap.as_deref(), key);
        // Apply anything the view just emitted so the next collect/render
        // reflects it (single-threaded immediate command loop).
        self.drain_commands();
        action
    }

    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<()> {
        self.drain_commands();
        let snap = self.collector.collect_cooperative(yield_fn)?;
        self.last = Some(Arc::new(snap));
        Ok(())
    }

    fn snapshot(&self) -> Option<Vec<u8>> {
        self.last
            .as_ref()
            .and_then(|s| self.collector.snapshot_bytes(s))
    }

    fn restore(&mut self, data: &[u8]) -> Result<()> {
        if let Some(snap) = self.collector.restore_snapshot(data)? {
            self.last = Some(Arc::new(snap));
        }
        Ok(())
    }
}
