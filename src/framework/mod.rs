// Framework module - provides unified module interface and application runner
//
// All monitoring modules (cpu, mem, vmm, irq, net, io, msr) implement
// the MonitorModule trait to integrate with the common framework.

pub mod app_runner;
pub mod background;
pub mod encoding;
pub mod event_loop;
pub mod keymap;
pub mod widgets;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;

/// Rendering contract between a shell (runner/replay) and the views it hosts.
///
/// The bottom hint/footer row has exactly one owner:
/// - The shell draws it below the module area ([`Self::HOST_OWNS_FOOTER`]).
/// - Or the shell delegates it to the active view ([`Self::VIEW_OWNS_FOOTER`]).
///
/// Nested pages (a CPU drill-down hosting process detail, a homepage hosting
/// a submodule, etc.) must receive the same context as their host. They paint
/// a footer only when the view owns it, so nesting can never stack two copies
/// of `h:Help q:Quit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderCtx {
    /// True when the view rendering this area must paint the trailing footer.
    pub paint_footer: bool,
}

impl RenderCtx {
    /// The outer shell already reserves a row and paints the hint bar.
    pub const HOST_OWNS_FOOTER: Self = Self {
        paint_footer: false,
    };

    /// The shell draws no hint bar; the top-level view must paint its own.
    pub const VIEW_OWNS_FOOTER: Self = Self { paint_footer: true };
}

/// Action returned by a module after handling a key event
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleAction {
    /// No action needed
    None,
    /// Quit the application
    Quit,
    /// Request a redraw
    Redraw,
    /// Switch to another tab by index
    SwitchTab(usize),
    /// Navigate to a sub-module from homepage (e.g., "cpu", "mem", "vmm", "irq")
    LaunchModule(String),
    /// Return to homepage from a sub-module
    BackToHome,
}

impl ModuleAction {
    /// Apply the L0 `q` binding to a key the module did not consume.
    ///
    /// `q` is global by design — [`keymap::BINDINGS`] lists it as
    /// [`keymap::Layer::Lifecycle`] and the hint bar advertises `q:Quit` in
    /// every view — but it is resolved *after* the module has seen the key,
    /// not before. A text-entry mode owns every printable character while it
    /// is open: irq's CPU-filter bar pushes any `Char` into its buffer, so a
    /// pre-emptive global `q` would quit the app instead of typing a `q`.
    ///
    /// Consuming the key (returning anything other than
    /// [`ModuleAction::None`]) is therefore how a module opts out; everything
    /// else falls through to here and quits.
    pub fn or_quit_on_q(self, key: KeyEvent) -> Self {
        if self == ModuleAction::None && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q'))
        {
            ModuleAction::Quit
        } else {
            self
        }
    }
}

/// All monitoring modules implement this trait to integrate with the framework.
///
/// The framework manages the event loop, terminal lifecycle, and rendering
/// coordination. Modules only need to implement data collection, rendering,
/// and key handling.
/// Background-collection support requires every module to be `Send` so it can
/// be moved into the worker thread (see `framework::background`).
pub trait MonitorModule: Send {
    /// Module display name (shown in tab bar and title)
    fn name(&self) -> &str;

    /// Collect latest data from system.
    /// Called on every tick interval.
    fn collect(&mut self) -> anyhow::Result<()>;

    /// Render UI into the given area.
    /// Called by the framework's draw loop. `ctx` states whether this view
    /// must paint the global footer row or the shell already owns it.
    fn render(&self, frame: &mut ratatui::Frame, area: Rect, ctx: RenderCtx);

    /// Handle keyboard input, return an action.
    /// The framework handles global keys (q, Ctrl+C, Tab for tab switching
    /// unless the active module claims it — see `keymap::module_owns_tab`).
    /// Module-specific keys are dispatched here.
    fn handle_key(&mut self, key: KeyEvent) -> ModuleAction;

    /// Whether this module needs a redraw.
    /// Modules can use this to implement dirty-flag rendering.
    fn needs_redraw(&self) -> bool {
        true
    }

    /// Mark the module as redrawn.
    fn mark_redrawn(&mut self) {}

    /// Serialize current snapshot for daemon recording.
    /// Returns None if serialization is not supported.
    fn snapshot(&self) -> Option<Vec<u8>> {
        None
    }

    /// Restore from a serialized snapshot for playback.
    fn restore(&mut self, _data: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Cooperative collection with CPU yielding support.
    ///
    /// In daemon mode, when the time budget is exhausted, the scheduler calls
    /// this method instead of `collect()`. The `yield_fn` callback yields CPU
    /// (via `sched_yield` + optional nanosleep) and should be called at natural
    /// break points during long-running collection loops.
    ///
    /// Default implementation: just calls `collect()` (no intermediate yields).
    /// Override this for modules with expensive /proc traversals.
    fn collect_cooperative(&mut self, _yield_fn: &mut dyn FnMut()) -> anyhow::Result<()> {
        self.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn an_unhandled_q_quits() {
        // The case the bug report hit: a module ignores `q`, so nothing
        // happened even though the hint bar advertises `q:Quit`.
        assert_eq!(
            ModuleAction::None.or_quit_on_q(key(KeyCode::Char('q'))),
            ModuleAction::Quit
        );
        assert_eq!(
            ModuleAction::None.or_quit_on_q(key(KeyCode::Char('Q'))),
            ModuleAction::Quit
        );
    }

    #[test]
    fn a_consumed_q_is_left_alone() {
        // This is what keeps a text-entry mode working: irq's CPU-filter bar
        // pushes `q` into its buffer and returns Redraw, which must not be
        // rewritten into a quit.
        for consumed in [
            ModuleAction::Redraw,
            ModuleAction::BackToHome,
            ModuleAction::SwitchTab(2),
            ModuleAction::LaunchModule("cpu".into()),
        ] {
            assert_eq!(
                consumed.clone().or_quit_on_q(key(KeyCode::Char('q'))),
                consumed,
                "a module that consumed `q` must keep its action"
            );
        }
    }

    #[test]
    fn other_unhandled_keys_are_not_turned_into_quit() {
        for code in [
            KeyCode::Char('x'),
            KeyCode::Char('1'),
            KeyCode::Esc,
            KeyCode::Enter,
            KeyCode::Up,
        ] {
            assert_eq!(
                ModuleAction::None.or_quit_on_q(key(code)),
                ModuleAction::None,
                "{code:?} must stay unhandled"
            );
        }
    }
}
