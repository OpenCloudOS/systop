// Improved event loop for the framework
//
// Uses crossterm's event polling with precise tick timing.
// Supports key events with modifiers (Ctrl, Alt, Shift) and
// provides a clean enum-based event interface.

use crossterm::event::{self, Event, KeyEvent};
use std::time::{Duration, Instant};

/// Events produced by the event loop
pub enum AppEvent {
    /// A tick event - time to collect data and redraw
    Tick,
    /// A key event from the user
    Key(KeyEvent),
    /// Terminal resize event
    Resize(u16, u16),
}

/// Event loop with precise tick timing
///
/// This wraps crossterm's event polling to provide a unified
/// tick + key event interface. The tick rate determines how
/// often data is collected and the UI is refreshed.
pub struct EventLoop {
    tick_rate: Duration,
    last_tick: Instant,
}

impl EventLoop {
    /// Create a new event loop with the given tick interval
    pub fn new(tick_rate: Duration) -> Self {
        Self {
            tick_rate,
            last_tick: Instant::now(),
        }
    }

    /// Wait for the next event.
    ///
    /// Returns Tick if the tick interval has elapsed,
    /// or a Key/Resize event if user input arrives first.
    /// This blocks until one of these conditions is met.
    pub fn next(&mut self) -> std::io::Result<AppEvent> {
        let timeout = self
            .tick_rate
            .checked_sub(self.last_tick.elapsed())
            .unwrap_or(Duration::ZERO);

        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(key) => return Ok(AppEvent::Key(key)),
                Event::Resize(w, h) => return Ok(AppEvent::Resize(w, h)),
                _ => {}
            }
        }

        // Check if tick interval has elapsed
        if self.last_tick.elapsed() >= self.tick_rate {
            self.last_tick = Instant::now();
            return Ok(AppEvent::Tick);
        }

        // No event, but timeout expired without completing tick interval
        // This can happen when a non-key event was consumed. Return tick
        // if we're close enough, otherwise loop again via recursive call.
        if self.last_tick.elapsed() >= self.tick_rate {
            self.last_tick = Instant::now();
            Ok(AppEvent::Tick)
        } else {
            // Recurse to wait for the remaining time
            self.next()
        }
    }

    /// Get the current tick rate
    pub fn tick_rate(&self) -> Duration {
        self.tick_rate
    }

    /// Update the tick rate dynamically
    pub fn set_tick_rate(&mut self, tick_rate: Duration) {
        self.tick_rate = tick_rate;
    }

    /// Time elapsed since last tick
    pub fn elapsed_since_tick(&self) -> Duration {
        self.last_tick.elapsed()
    }
}
