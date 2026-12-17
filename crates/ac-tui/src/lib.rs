//! `ac_tui` — Agent Control Ratatui TUI crate.

pub mod app;
pub mod client;
pub mod clipboard;
pub mod event;
pub mod keybinding;
pub mod launch;
pub mod prompt_history;
pub mod terminal_buffer;
pub mod ui;
pub mod views;

use anyhow::Result;
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{
    io::stdout,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio_stream::StreamExt;

const DAEMON_PROBE_IDLE_INTERVAL: Duration = Duration::from_secs(5);
const DAEMON_PROBE_RECOVERY_INTERVAL: Duration = Duration::from_secs(2);
const SUBSCRIBE_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Throttles periodic daemon reachability probes and independent event-stream resubscription.
struct DaemonMonitor {
    last_probe: Instant,
    last_subscribe_attempt: Instant,
}

impl DaemonMonitor {
    fn new(now: Instant, initial_subscribed: bool) -> Self {
        Self {
            last_probe: now,
            last_subscribe_attempt: if initial_subscribed {
                now
            } else {
                now.checked_sub(SUBSCRIBE_RETRY_INTERVAL).unwrap_or(now)
            },
        }
    }

    fn should_probe(&mut self, now: Instant, connected: bool, has_event_rx: bool) -> bool {
        let interval = if connected && has_event_rx {
            DAEMON_PROBE_IDLE_INTERVAL
        } else {
            DAEMON_PROBE_RECOVERY_INTERVAL
        };
        if now.saturating_duration_since(self.last_probe) >= interval {
            self.last_probe = now;
            true
        } else {
            false
        }
    }

    fn allow_immediate_subscribe(&mut self, now: Instant) {
        self.last_subscribe_attempt = now.checked_sub(SUBSCRIBE_RETRY_INTERVAL).unwrap_or(now);
    }

    fn should_retry_subscribe(
        &mut self,
        now: Instant,
        connected: bool,
        has_event_rx: bool,
    ) -> bool {
        if !connected || has_event_rx {
            return false;
        }
        if now.saturating_duration_since(self.last_subscribe_attempt) >= SUBSCRIBE_RETRY_INTERVAL {
            self.last_subscribe_attempt = now;
            true
        } else {
            false
        }
    }
}

pub use app::App;
pub use client::ApiClient;

/// RAII guard ensuring the terminal is always returned to canonical state on exit or panic.
pub struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show,
            crossterm::cursor::SetCursorStyle::DefaultUserShape,
        );
    }
}

/// Run the interactive Ratatui TUI dashboard until user exits.
pub async fn run_tui(socket_path: PathBuf) -> Result<()> {
    // ── 1. Setup terminal ───────────────────────────────────────────────────
    enable_raw_mode()?;
    let mut out = stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture
    )?;
    if supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _guard = TerminalGuard;

    // Install panic hook to restore terminal before printing panics
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show,
            crossterm::cursor::SetCursorStyle::DefaultUserShape,
        );
        prev_hook(info);
    }));

    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    // ── 2. Setup App & API Client ───────────────────────────────────────────
    let client = ApiClient::new(socket_path);
    let mut app = App::new();

    // Initial data load
    event::refresh_data(&mut app, &client).await;

    // Detect the installed agy's permission modes off the UI thread so the
    // start-session form opens instantly.
    tokio::task::spawn_blocking(ac_core::agy_launch::supported_permission_modes);

    // Connect event subscriber stream
    let mut event_rx = client.subscribe_events().await.ok();
    let mut daemon_monitor = DaemonMonitor::new(Instant::now(), event_rx.is_some());

    // Event reader stream
    let mut reader = EventStream::new();
    let mut tick_interval = tokio::time::interval(Duration::from_millis(33));

    // ── 3. Main Event Loop ──────────────────────────────────────────────────
    loop {
        terminal.draw(|f| ui::draw(f, &app))?;

        if app.should_quit {
            break;
        }

        tokio::select! {
            // OS interrupt signal (Ctrl+C from outside / SIGINT)
            _ = tokio::signal::ctrl_c() => {
                app.should_quit = true;
            }

            // Terminal input
            Some(Ok(evt)) = reader.next() => {
                match evt {
                    Event::Key(key) => {
                        let _ = event::handle_key(&mut app, &client, key).await;
                    }
                    Event::Mouse(mouse) => {
                        let _ = event::handle_mouse(&mut app, &client, mouse).await;
                    }
                    Event::Paste(ref text) => {
                        let _ = event::handle_paste(&mut app, &client, text).await;
                    }
                    Event::Resize(cols, rows) => {
                        let _ = terminal.clear();
                        let panes = views::session_detail::pane_geometries(&app, cols, rows);
                        if panes.is_empty() {
                            let p_rows = if app.fullscreen_terminal {
                                rows.max(1)
                            } else {
                                rows.saturating_sub(2).max(1)
                            };
                            app.resize_session_terminals(p_rows, cols.max(1));
                        } else {
                            let default_rect = panes[0].rect;
                            app.resize_session_terminals(
                                default_rect.height.max(1),
                                default_rect.width.max(1),
                            );
                            for pane in &panes {
                                let p_rows = pane.rect.height.max(1);
                                let p_cols = pane.rect.width.max(1);
                                app.resize_session_terminal(&pane.session_id.0, p_rows, p_cols);
                                let _ = client.resize_session(&pane.session_id, p_rows, p_cols).await;
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Daemon live event stream
            Some(agent_evt) = async {
                let res = match event_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                };
                if res.is_none() {
                    event_rx = None;
                    daemon_monitor.allow_immediate_subscribe(Instant::now());
                }
                res
            } => {
                app.apply_event(agent_evt);
                if let Some(ref mut rx) = event_rx {
                    while let Ok(next_evt) = rx.try_recv() {
                        app.apply_event(next_evt);
                    }
                    app.drain_terminal_notifications();
                }
            }

            // Periodic tick for animations, status expiry, and reconnection
            _ = tick_interval.tick() => {
                app.clear_expired_status();
                event::handle_mouse_autoscroll(&mut app);
                event::poll_agy_login(&mut app, &client).await;
                launch::poll_jobs(&mut app);
                if app.drain_background_notices() {
                    event::refresh_data(&mut app, &client).await;
                }
                app.drain_terminal_notifications();
                // Throttled daemon reachability probe & automatic event-stream resubscribe
                let now = Instant::now();
                if daemon_monitor.should_probe(now, app.daemon_connected, event_rx.is_some()) {
                    let reachable = client.check_daemon().await;
                    if reachable != app.daemon_connected {
                        app.daemon_connected = reachable;
                        if reachable {
                            app.set_status("Reconnected to daemon", app::StatusType::Success);
                            event::refresh_data(&mut app, &client).await;
                            daemon_monitor.allow_immediate_subscribe(now);
                        } else {
                            app.set_status("Lost connection to daemon", app::StatusType::Warning);
                            event_rx = None;
                        }
                    }
                }
                if daemon_monitor.should_retry_subscribe(
                    now,
                    app.daemon_connected,
                    event_rx.is_some(),
                ) {
                    event_rx = client.subscribe_events().await.ok();
                }
            }
        }
    }

    // ── 4. Restore terminal ─────────────────────────────────────────────────
    // Never leave a login callback listener running after the TUI exits.
    event::cancel_agy_login(&mut app);
    drop(_guard);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_monitor_throttles_probes_and_retries_dropped_subscription() {
        let t0 = Instant::now();
        let mut monitor = DaemonMonitor::new(t0, false);

        // 33ms ticks must not probe the daemon continuously.
        let t_tick = t0 + Duration::from_millis(33);
        assert!(!monitor.should_probe(t_tick, true, true));
        assert!(!monitor.should_probe(t_tick, true, false));

        // Even while connected (no state transition), a missing event_rx triggers subscribe retry.
        assert!(monitor.should_retry_subscribe(t_tick, true, false));
        // Subsequent tick within backoff does not hammer subscribe_events.
        assert!(!monitor.should_retry_subscribe(t_tick + Duration::from_millis(100), true, false));

        // Healthy idle stream waits the full idle probe interval (5s).
        assert!(!monitor.should_probe(t0 + Duration::from_secs(4), true, true));
        assert!(monitor.should_probe(t0 + DAEMON_PROBE_IDLE_INTERVAL, true, true));

        // Missing stream or disconnected daemon probes on the faster recovery interval (2s).
        let t1 = t0 + DAEMON_PROBE_IDLE_INTERVAL;
        assert!(!monitor.should_probe(t1 + Duration::from_secs(1), true, false));
        assert!(monitor.should_probe(t1 + DAEMON_PROBE_RECOVERY_INTERVAL, true, false));
    }
}
