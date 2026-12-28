// Unified application runner
//
// Manages terminal lifecycle, event dispatching, and rendering
// coordination for all monitoring modules.

use std::io;
use std::time::Duration;

use anyhow::Result;
use crossterm::{
    event::{KeyCode, KeyModifiers},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Tabs},
};

use super::event_loop::{AppEvent, EventLoop};
use super::keymap;
use super::{ModuleAction, MonitorModule, RenderCtx};

/// Configuration for the AppRunner
pub struct AppConfig {
    /// Refresh interval in milliseconds
    pub tick: u64,
    /// Application title
    pub title: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            tick: 1000,
            title: "systop".to_string(),
        }
    }
}

/// Unified application runner that manages one or more MonitorModules
pub struct AppRunner {
    config: AppConfig,
    modules: Vec<Box<dyn MonitorModule>>,
    active_tab: usize,
    running: bool,
    /// Homepage mode: module factories for launching sub-modules
    homepage_mode: bool,
    /// Factory closures to create sub-modules on demand
    module_factories: Vec<(String, Box<dyn Fn() -> Box<dyn MonitorModule>>)>,
    /// When a sub-module is launched, it's stored here
    launched_module: Option<Box<dyn MonitorModule>>,
}

impl AppRunner {
    /// Create a new AppRunner with the given configuration
    pub fn new(config: AppConfig) -> Self {
        Self {
            config,
            modules: Vec::new(),
            active_tab: 0,
            running: true,
            homepage_mode: false,
            module_factories: Vec::new(),
            launched_module: None,
        }
    }

    /// Enable homepage mode: the first module is the homepage,
    /// and sub-modules can be launched via ModuleAction::LaunchModule
    pub fn set_homepage_mode(&mut self, enabled: bool) {
        self.homepage_mode = enabled;
    }

    /// Register a module factory for launching sub-modules from homepage
    pub fn register_module_factory(
        &mut self,
        name: impl Into<String>,
        factory: impl Fn() -> Box<dyn MonitorModule> + 'static,
    ) {
        self.module_factories.push((name.into(), Box::new(factory)));
    }

    /// Add a monitoring module
    pub fn add_module(&mut self, module: Box<dyn MonitorModule>) {
        self.modules.push(module);
    }

    /// Set the initial active tab index (for starting on a specific tab)
    pub fn set_initial_tab(&mut self, idx: usize) {
        self.active_tab = idx;
    }

    /// Run the application
    ///
    /// This takes ownership of the terminal, sets up raw mode and alternate screen,
    /// runs the event loop, and restores the terminal on exit.
    pub fn run(&mut self) -> Result<()> {
        // Pre-check: ensure we have a usable TTY for interactive input.
        // crossterm's event reader requires either stdin to be a TTY or /dev/tty to be openable.
        // Without this, we get an unhelpful "Failed to initialize input reader" error later.
        Self::check_tty_available()?;

        // Setup terminal
        terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;

        // Run the main loop
        let result = self.main_loop(&mut terminal);

        // Restore terminal (always, even on error)
        terminal::disable_raw_mode()?;
        execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
        terminal.show_cursor()?;

        result
    }

    /// Main event loop
    fn main_loop(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        let mut event_loop = EventLoop::new(Duration::from_millis(self.config.tick));

        // Initial data collection for all modules
        for module in &mut self.modules {
            let _ = module.collect();
        }

        // Initial render
        self.draw(terminal)?;

        while self.running {
            match event_loop.next()? {
                AppEvent::Tick => {
                    // In homepage mode with launched sub-module, collect for it
                    if self.homepage_mode {
                        if let Some(ref mut launched) = self.launched_module {
                            let _ = launched.collect();
                        } else if let Some(module) = self.modules.get_mut(self.active_tab) {
                            let _ = module.collect();
                        }
                    } else if let Some(module) = self.modules.get_mut(self.active_tab) {
                        module.collect()?;
                    }
                    self.draw(terminal)?;
                }
                AppEvent::Key(key) => {
                    let action = self.handle_key(key);
                    match action {
                        ModuleAction::Quit => {
                            self.running = false;
                        }
                        ModuleAction::Redraw => {
                            self.draw(terminal)?;
                        }
                        ModuleAction::SwitchTab(idx) => {
                            if idx < self.modules.len() {
                                self.active_tab = idx;
                                // Collect data for newly active module
                                if let Some(module) = self.modules.get_mut(self.active_tab) {
                                    let _ = module.collect();
                                }
                                self.draw(terminal)?;
                            }
                        }
                        ModuleAction::LaunchModule(name) => {
                            if self.homepage_mode {
                                self.launch_submodule(&name);
                                self.draw(terminal)?;
                            }
                        }
                        ModuleAction::BackToHome => {
                            if self.homepage_mode {
                                self.return_to_home();
                                self.draw(terminal)?;
                            }
                        }
                        ModuleAction::None => {}
                    }
                }
                AppEvent::Resize(_, _) => {
                    self.draw(terminal)?;
                }
            }
        }

        Ok(())
    }

    /// Whether the active module keeps `Tab` / `BackTab` for itself.
    fn active_module_owns_tab(&self) -> bool {
        self.modules
            .get(self.active_tab)
            .is_some_and(|m| keymap::module_owns_tab(m.name()))
    }

    /// Handle key events - global keys first, then delegate to module
    fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> ModuleAction {
        // Global key bindings
        match key.code {
            // Quit on Ctrl+C always
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return ModuleAction::Quit;
            }
            _ => {}
        }

        // In homepage mode with a launched sub-module
        if self.homepage_mode
            && let Some(ref mut launched) = self.launched_module
        {
            // Esc/Backspace returns to home
            match key.code {
                KeyCode::Esc | KeyCode::Backspace => {
                    return ModuleAction::BackToHome;
                }
                _ => {}
            }
            // Delegate to sub-module (it may also return BackToHome)
            let action = launched.handle_key(key).or_quit_on_q(key);
            if action == ModuleAction::Quit {
                // In homepage mode, quit from sub-module goes back to home
                return ModuleAction::BackToHome;
            }
            return action;
        }

        // Tab switching with number keys (1-9) when multiple modules
        match key.code {
            KeyCode::Char(c) if c.is_ascii_digit() && self.modules.len() > 1 => {
                let idx = (c as usize) - ('1' as usize);
                if idx < self.modules.len() {
                    return ModuleAction::SwitchTab(idx);
                }
            }
            KeyCode::F(n) if (1..=9).contains(&n) && self.modules.len() > 1 => {
                let idx = (n as usize) - 1;
                if idx < self.modules.len() {
                    return ModuleAction::SwitchTab(idx);
                }
            }
            // Tab / BackTab cycle top-level tabs when there is more than one,
            // unless the active module owns them (CPU cycles its bar-chart
            // metric with them — see keymap::module_owns_tab). With a single
            // module they always fall through to that module.
            KeyCode::Tab if self.modules.len() > 1 && !self.active_module_owns_tab() => {
                return ModuleAction::SwitchTab((self.active_tab + 1) % self.modules.len());
            }
            KeyCode::BackTab if self.modules.len() > 1 && !self.active_module_owns_tab() => {
                return ModuleAction::SwitchTab(
                    (self.active_tab + self.modules.len() - 1) % self.modules.len(),
                );
            }
            _ => {}
        }

        // Delegate to active module (homepage or single module).
        //
        // `q` is settled here rather than in the global block above: modules
        // with a text-entry mode consume every character, and a pre-emptive
        // `q` would quit mid-edit. See `ModuleAction::or_quit_on_q`.
        if let Some(module) = self.modules.get_mut(self.active_tab) {
            return module.handle_key(key).or_quit_on_q(key);
        }

        ModuleAction::None
    }

    /// Draw the UI
    fn draw(&self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        terminal.draw(|frame| {
            let size = frame.area();

            // Homepage mode with launched sub-module: full-screen sub-module
            if self.homepage_mode {
                if let Some(ref launched) = self.launched_module {
                    // No outer hint bar in this mode, so the launched module
                    // owns the footer if its current page needs one.
                    launched.render(frame, size, RenderCtx::VIEW_OWNS_FOOTER);
                } else {
                    // Homepage itself paints its state/footer row.
                    self.render_active_module(frame, size, RenderCtx::VIEW_OWNS_FOOTER);
                }
            } else if self.modules.len() > 1 {
                // Multi-module layout: tab bar + module content + help bar
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3), // Tab bar
                        Constraint::Min(0),    // Module content
                        Constraint::Length(1), // Help bar
                    ])
                    .split(size);

                self.render_tab_bar(frame, chunks[0]);
                self.render_active_module(frame, chunks[1], RenderCtx::HOST_OWNS_FOOTER);
                self.render_help_bar(frame, chunks[2]);
            } else {
                // Single module layout: module content + help bar
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Min(0),    // Module content
                        Constraint::Length(1), // Help bar
                    ])
                    .split(size);

                self.render_active_module(frame, chunks[0], RenderCtx::HOST_OWNS_FOOTER);
                self.render_help_bar(frame, chunks[1]);
            }
        })?;

        Ok(())
    }

    /// Render the tab bar for multi-module layout
    fn render_tab_bar(&self, frame: &mut ratatui::Frame, area: Rect) {
        let titles: Vec<Line> = self
            .modules
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let style = if i == self.active_tab {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                Line::from(Span::styled(format!(" {} ", m.name()), style))
            })
            .collect();

        let tabs = Tabs::new(titles)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} ", self.config.title)),
            )
            .select(self.active_tab)
            .style(Style::default().fg(Color::White))
            .highlight_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .divider(Span::raw("|"));

        frame.render_widget(tabs, area);
    }

    /// Render the active module's content. The shell owns the footer in
    /// normal module layouts, so the module receives `ctx`.
    fn render_active_module(&self, frame: &mut ratatui::Frame, area: Rect, ctx: RenderCtx) {
        if let Some(module) = self.modules.get(self.active_tab) {
            module.render(frame, area, ctx);
        }
    }

    /// Render the bottom help bar
    fn render_help_bar(&self, frame: &mut ratatui::Frame, area: Rect) {
        // Hints derive from the shared key registry (doc/zh/keybindings.md), so
        // `top` and `replay` show the same, never-stale key hints. Only keys
        // valid in every context are listed; per-module keys live in each
        // module's own help overlay (`h`).
        let module = self.modules.get(self.active_tab).map(|m| m.name());
        let help = Paragraph::new(keymap::hint_line(
            keymap::HintContext::for_module(self.modules.len(), module),
            area.width as usize,
        ));
        frame.render_widget(help, area);
    }

    /// Launch a sub-module by name (homepage mode)
    fn launch_submodule(&mut self, name: &str) {
        let name_lower = name.to_lowercase();
        for (factory_name, factory) in &self.module_factories {
            if factory_name.to_lowercase() == name_lower {
                let mut module = factory();
                let _ = module.collect();
                self.launched_module = Some(module);
                return;
            }
        }
    }

    /// Return to homepage from a launched sub-module
    fn return_to_home(&mut self) {
        self.launched_module = None;
        // Re-collect homepage data
        if let Some(module) = self.modules.get_mut(self.active_tab) {
            let _ = module.collect();
        }
    }

    /// Check that a TTY is available for interactive input.
    ///
    /// crossterm requires either stdin to be a TTY or `/dev/tty` to be openable.
    /// Additionally, the event polling subsystem (mio/epoll) must be functional.
    /// This pre-check provides a clear, actionable error message instead of
    /// the cryptic "Failed to initialize input reader" from crossterm.
    pub(crate) fn check_tty_available() -> Result<()> {
        use crossterm::event;
        use std::time::Duration;

        let stdin_is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) == 1 };
        if !stdin_is_tty {
            // stdin is not a TTY (e.g. piped or redirected), try /dev/tty
            if let Err(e) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
            {
                anyhow::bail!(
                    "No TTY available for interactive input (stdin is not a terminal and /dev/tty: {}). \
                     systop requires an interactive terminal. \
                     If running via SSH, make sure to use `ssh -t` to allocate a PTY.",
                    e
                );
            }
        }

        // Also probe crossterm's event system to catch mio/epoll/signal initialization
        // failures early.  crossterm silently swallows the actual error from
        // UnixInternalEventSource::new() (via `.ok()`) and later returns a generic
        // "Failed to initialize input reader".  We call event::poll here so the global
        // reader is initialized.  If it fails, we run a manual diagnostic to pinpoint
        // the exact cause and report it.
        if event::poll(Duration::from_millis(0)).is_err() {
            // crossterm init failed — run step-by-step diagnosis
            let mut diag = Vec::new();

            // Step 1: tty fd
            let _tty_ok = if stdin_is_tty {
                diag.push(format!("stdin is a TTY (fd {})", libc::STDIN_FILENO));
                true
            } else {
                match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                {
                    Ok(_) => {
                        diag.push("/dev/tty opened OK".into());
                        true
                    }
                    Err(e) => {
                        diag.push(format!("/dev/tty open failed: {}", e));
                        false
                    }
                }
            };

            // Step 2: epoll (required by mio for event polling)
            let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if epoll_fd >= 0 {
                diag.push("epoll_create1() OK".into());
                unsafe {
                    libc::close(epoll_fd);
                }
            } else {
                let e = std::io::Error::last_os_error();
                diag.push(format!("epoll_create1() FAILED: {} — the kernel may not support epoll or the fd limit is exhausted", e));
            }

            // Step 3: Unix socket pair (needed by signal-hook-mio for self-pipe)
            match std::os::unix::net::UnixStream::pair() {
                Ok(_) => diag.push("UnixStream::pair() OK".into()),
                Err(e) => diag.push(format!(
                    "UnixStream::pair() FAILED: {} — cannot create socket pair for signal handling",
                    e
                )),
            }

            // Step 4: check fd limit (both getrlimit and manual enumeration)
            let mut rlim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            let getrlimit_ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
            if getrlimit_ok == 0 {
                // Count open fds by probing with fcntl (more reliable than /proc/self/fd)
                let mut open_count = 0u32;
                let check_limit = std::cmp::min(rlim.rlim_cur as i32, 4096);
                for fd in 0..check_limit {
                    if unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1 {
                        open_count += 1;
                    }
                }
                diag.push(format!(
                    "fd limit: cur={}, max={}, actually open={} (checked 0..{})",
                    rlim.rlim_cur, rlim.rlim_max, open_count, check_limit
                ));
                if open_count as u64 >= rlim.rlim_cur.saturating_sub(10) {
                    diag.push(format!(
                        "⚠ fd exhaustion detected: {} of {} fds in use! The parent process or shell likely leaked fds.",
                        open_count, rlim.rlim_cur
                    ));
                }
            }

            // Step 5: system-wide fd usage
            if let Ok(file_nr) = std::fs::read_to_string("/proc/sys/fs/file-nr") {
                diag.push(format!("system file-nr: {}", file_nr.trim()));
            }

            // Step 6: /proc/self/limits for the actual limit seen by the kernel
            if let Ok(limits) = std::fs::read_to_string("/proc/self/limits") {
                for line in limits.lines() {
                    if line.contains("open files") {
                        diag.push(format!("/proc/self/limits: {}", line.trim()));
                        break;
                    }
                }
            }

            // Step 7: check /dev/tty permissions if applicable
            if !stdin_is_tty {
                match std::fs::metadata("/dev/tty") {
                    Ok(m) => {
                        use std::os::unix::fs::MetadataExt;
                        diag.push(format!(
                            "/dev/tty mode: {:o}, uid: {}, gid: {}",
                            m.mode(),
                            m.uid(),
                            m.gid()
                        ));
                    }
                    Err(e) => diag.push(format!("/dev/tty stat failed: {}", e)),
                }
            }

            let diag_str = diag.join("\n  ");

            // Build a fd-limit fix hint. If the hard limit is higher than the
            // soft limit, the user can raise the soft limit in the current
            // shell without root; otherwise they need to bump the hard limit
            // via systemd / limits.conf / container runtime.
            let suggested = if getrlimit_ok == 0 && rlim.rlim_max > rlim.rlim_cur {
                std::cmp::min(rlim.rlim_max, 65536)
            } else {
                65536
            };
            let fd_fix_hint = if getrlimit_ok == 0 && rlim.rlim_max > rlim.rlim_cur {
                format!(
                    "How to raise the fd limit:\n  \
                     - Temporary (this shell, no root needed, hard limit is {}):\n      \
                         ulimit -n {}\n      \
                         then re-run systop\n  \
                     - Permanent (systemd service): add `LimitNOFILE={}` under [Service]\n  \
                     - Permanent (login shell): add `* soft nofile {}` to /etc/security/limits.conf",
                    rlim.rlim_max, suggested, suggested, suggested,
                )
            } else {
                format!(
                    "How to raise the fd limit:\n  \
                     - Temporary (this shell, requires root if raising the hard limit):\n      \
                         ulimit -Hn {0} && ulimit -n {0}\n      \
                         then re-run systop\n  \
                     - Permanent (systemd service): add `LimitNOFILE={0}` under [Service]\n  \
                     - Permanent (login shell): add `* soft nofile {0}` and `* hard nofile {0}` to /etc/security/limits.conf",
                    suggested,
                )
            };

            anyhow::bail!(
                "Failed to initialize terminal event system.\n\
                 Diagnostic:\n  {}\n\n\
                 This is usually caused by: \n  \
                 1) stdin is not a terminal and /dev/tty is not accessible\n  \
                 2) the system fd limit (ulimit -n) is too low or exhausted\n  \
                 3) running in a restricted container without /dev/tty\n\n\
                 If running via SSH, use `ssh -t` to allocate a PTY.\n\n\
                 {}",
                diag_str,
                fd_fix_hint,
            );
        }
        Ok(())
    }
}

/// Delegate all `MonitorModule` methods to the inner trait object so a
/// `Box<dyn MonitorModule>` can be used wherever a `MonitorModule` is expected
/// (e.g. `run_module`).
impl MonitorModule for Box<dyn MonitorModule> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn collect(&mut self) -> anyhow::Result<()> {
        (**self).collect()
    }
    fn render(&self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect, ctx: RenderCtx) {
        (**self).render(frame, area, ctx)
    }
    fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> ModuleAction {
        (**self).handle_key(key)
    }
    fn needs_redraw(&self) -> bool {
        (**self).needs_redraw()
    }
    fn mark_redrawn(&mut self) {
        (**self).mark_redrawn()
    }
    fn snapshot(&self) -> Option<Vec<u8>> {
        (**self).snapshot()
    }
    fn restore(&mut self, data: &[u8]) -> anyhow::Result<()> {
        (**self).restore(data)
    }
    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> anyhow::Result<()> {
        (**self).collect_cooperative(yield_fn)
    }
}

/// Build an `AppRunner` for a single module and run it to completion.
///
/// Convenience wrapper for standalone `systop <module>` subcommands so each
/// module's `run()` doesn't repeat the `AppRunner::new` + `add_module` + `run`
/// boilerplate.
pub fn run_module<M: MonitorModule + 'static>(module: M, title: &str, tick: u64) -> Result<()> {
    let mut runner = AppRunner::new(AppConfig {
        tick,
        title: title.to_string(),
    });
    runner.add_module(Box::new(module));
    runner.run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Minimal module that records whether it received `Tab`.
    struct Probe {
        name: &'static str,
        tabs: std::sync::Arc<AtomicUsize>,
    }

    impl MonitorModule for Probe {
        fn name(&self) -> &str {
            self.name
        }
        fn collect(&mut self) -> Result<()> {
            Ok(())
        }
        fn render(&self, _frame: &mut ratatui::Frame, _area: Rect, _ctx: RenderCtx) {}
        fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> ModuleAction {
            if key.code == KeyCode::Tab {
                self.tabs.fetch_add(1, Ordering::Relaxed);
            }
            ModuleAction::Redraw
        }
    }

    fn runner_with(names: &[&'static str]) -> (AppRunner, std::sync::Arc<AtomicUsize>) {
        let mut r = AppRunner::new(AppConfig {
            tick: 1000,
            title: "test".to_string(),
        });
        let tabs = std::sync::Arc::new(AtomicUsize::new(0));
        for name in names {
            r.add_module(Box::new(Probe {
                name,
                tabs: tabs.clone(),
            }));
        }
        (r, tabs)
    }

    #[test]
    fn cpu_and_irq_keep_tab_even_with_multiple_modules() {
        let key = crossterm::event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        for module in ["CPU", "IRQ"] {
            let (mut r, tabs) = runner_with(&[module, "Memory"]);
            assert_eq!(r.handle_key(key), ModuleAction::Redraw);
            assert_eq!(
                tabs.load(Ordering::Relaxed),
                1,
                "Tab must reach {module}, which renders a view tab bar"
            );
        }
    }

    #[test]
    fn other_modules_let_tab_switch_top_level_tabs() {
        let (mut r, tabs) = runner_with(&["Memory", "CPU"]);
        let key = crossterm::event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(r.handle_key(key), ModuleAction::SwitchTab(1));
        assert_eq!(tabs.load(Ordering::Relaxed), 0, "runner must keep Tab");

        // After switching to the CPU tab, Tab belongs to the module.
        r.set_initial_tab(1);
        assert_eq!(r.handle_key(key), ModuleAction::Redraw);
        assert_eq!(tabs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn single_module_always_receives_tab() {
        let (mut r, tabs) = runner_with(&["Memory"]);
        let key = crossterm::event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(r.handle_key(key), ModuleAction::Redraw);
        assert_eq!(tabs.load(Ordering::Relaxed), 1);
    }
}
