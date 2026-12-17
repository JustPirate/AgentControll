//! Modal dialog popup rendering.

use ratatui::{
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};

use crate::app::{AgyAddStep, App, Modal};

/// Helper to center a rectangular area on the screen with minimum width and height bounds.
fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    centered_rect_min(percent_x, percent_y, 54, 9, r)
}

fn centered_rect_min(percent_x: u16, percent_y: u16, min_w: u16, min_h: u16, r: Rect) -> Rect {
    if r.width == 0 || r.height == 0 {
        return Rect::default();
    }
    let w = ((r.width as u32 * percent_x as u32 / 100) as u16)
        .max(min_w)
        .min(r.width);
    let h = ((r.height as u32 * percent_y as u32 / 100) as u16)
        .max(min_h)
        .min(r.height);
    let x = r.x + (r.width.saturating_sub(w)) / 2;
    let y = r.y + (r.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

pub fn render(f: &mut Frame, app: &App) {
    if f.area().width == 0 || f.area().height == 0 {
        return;
    }

    let modal = match &app.active_modal {
        Some(m) => m,
        None => return,
    };

    match modal {
        Modal::Steer { session_id, input } => {
            let area = centered_rect(60, 25, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    format!(" Steer Session: {} ", session_id.0),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let lines = vec![
                Line::from(Span::styled(
                    "Type instruction to inject into the running agent:",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "> ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        input,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("█", Style::default().fg(Color::Cyan)),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "[Enter] Send Steer",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("    "),
                    Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::Reply {
            interaction_id,
            input,
        } => {
            let area = centered_rect(60, 25, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(Span::styled(
                    format!(" Reply to Interaction: {} ", interaction_id.0),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));

            let lines = vec![
                Line::from(Span::styled(
                    "Type response to answer agent's question or decision rationale:",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "> ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        input,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("█", Style::default().fg(Color::Yellow)),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "[Enter] Submit Reply",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("    "),
                    Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::ConfirmStop { session_id } => {
            let area = centered_rect(50, 20, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red))
                .title(Span::styled(
                    " Confirm Stop Session ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));

            let lines = vec![
                Line::from(Span::styled(
                    format!("Are you sure you want to stop session {}?", session_id.0),
                    Style::default().fg(Color::White),
                )),
                Line::from(Span::styled(
                    "This will terminate the agent adapter and reclaim workspaces.",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "  [y/Enter] Confirm Stop  ",
                        Style::default()
                            .fg(Color::White)
                            .bg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("     "),
                    Span::styled(
                        "  [n/Esc] Cancel  ",
                        Style::default().fg(Color::Black).bg(Color::DarkGray),
                    ),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .alignment(Alignment::Center);
            f.render_widget(p, area);
        }

        Modal::AgyAddAccount { label, step } => {
            let key = |k: &'static str| {
                Span::styled(
                    k,
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            };
            let dim = Style::default().fg(Color::DarkGray);
            let bold = Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD);
            let (title, color, lines): (&str, Color, Vec<Line>) = match step {
                AgyAddStep::Name { error } => {
                    let mut l = vec![
                        Line::from(""),
                        Line::from(Span::styled(" Account name:", bold)),
                        Line::from(vec![
                            Span::styled(" > ", Style::default().fg(Color::Cyan)),
                            Span::styled(label.as_str(), bold),
                            Span::styled("█", Style::default().fg(Color::Cyan)),
                        ]),
                        Line::from(Span::styled("   e.g. Personal Google, College Google", dim)),
                        Line::from(""),
                    ];
                    if let Some(e) = error {
                        l.push(Line::from(Span::styled(
                            format!(" {e}"),
                            Style::default().fg(Color::Red),
                        )));
                        l.push(Line::from(""));
                    }
                    l.push(Line::from(vec![
                        key(" Enter "),
                        Span::raw(" Continue   "),
                        key(" Esc "),
                        Span::raw(" Cancel   "),
                        Span::styled("Ctrl+O other provider", dim),
                    ]));
                    (" Add Antigravity Account ", Color::Cyan, l)
                }
                AgyAddStep::Method => {
                    let options = [
                        (
                            "Login with Browser",
                            "Open your default browser on this machine.",
                        ),
                        (
                            "Generate Login Link",
                            "Get a link to open on another device or send to someone.",
                        ),
                        (
                            "Import Existing Credentials",
                            "Use this machine's existing agy login.",
                        ),
                    ];
                    let mut l = vec![
                        Line::from(""),
                        Line::from(Span::styled(format!(" Account: {label}"), bold)),
                        Line::from(""),
                        Line::from(Span::styled(" Authentication:", bold)),
                        Line::from(""),
                    ];
                    for (i, (name, desc)) in options.iter().enumerate() {
                        let sel = i == app.agy_add_method % options.len();
                        l.push(Line::from(vec![
                            Span::styled(
                                if sel { "  > " } else { "    " },
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                *name,
                                if sel {
                                    bold.fg(Color::Cyan)
                                } else {
                                    Style::default().fg(Color::White)
                                },
                            ),
                        ]));
                        if sel {
                            l.push(Line::from(Span::styled(format!("      {desc}"), dim)));
                        }
                    }
                    l.push(Line::from(""));
                    l.push(Line::from(vec![
                        key(" ↑↓ "),
                        Span::raw(" Select   "),
                        key(" Enter "),
                        Span::raw(" Continue   "),
                        key(" Esc "),
                        Span::raw(" Cancel"),
                    ]));
                    (" Add Antigravity Account ", Color::Cyan, l)
                }
                AgyAddStep::Link {
                    url,
                    phone_url,
                    show_qr,
                    deadline,
                    paste,
                    notice,
                } => {
                    let left = deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_secs();
                    let mut l = vec![
                        Line::from(""),
                        Line::from(Span::styled(format!(" Account: {label}"), bold)),
                    ];

                    let qr_target = phone_url.as_deref().unwrap_or(url.as_str());

                    if *show_qr {
                        if let Some(matrix) = ac_core::agy_auth::qr_matrix(qr_target) {
                            l.push(Line::from(""));
                            l.push(Line::from(Span::styled(
                                " Scan with your phone camera to sign in:",
                                bold,
                            )));
                            l.push(Line::from(""));
                            let total_cols = matrix.len();
                            for y in (0..total_cols).step_by(2) {
                                let mut spans = vec![Span::raw("   ")];
                                let bottom_iter = matrix
                                    .get(y + 1)
                                    .into_iter()
                                    .flat_map(|row| row.iter().copied())
                                    .chain(std::iter::repeat(false));
                                for (&top, bottom) in
                                    matrix[y].iter().take(total_cols).zip(bottom_iter)
                                {
                                    let (fg, bg) = match (top, bottom) {
                                        (true, true) => (Color::Black, Color::Black),
                                        (true, false) => (Color::Black, Color::White),
                                        (false, true) => (Color::White, Color::Black),
                                        (false, false) => (Color::White, Color::White),
                                    };
                                    spans.push(Span::styled("▀", Style::default().fg(fg).bg(bg)));
                                }
                                l.push(Line::from(spans));
                            }
                        }

                        if let Some(phone) = phone_url {
                            l.push(Line::from(""));
                            l.push(Line::from(vec![
                                Span::styled(" Cross-Device / Phone Portal: ", bold),
                                Span::styled(phone.as_str(), Style::default().fg(Color::Yellow)),
                            ]));
                        }

                        l.push(Line::from(""));
                        l.push(Line::from(vec![
                            Span::raw(" "),
                            key(" [ Show Details & Paste ] "),
                            Span::styled(" Tab / q   ", dim),
                            key(" [ Copy Link ] "),
                            Span::styled(" c", dim),
                        ]));
                        l.push(Line::from(""));
                        l.push(Line::from(Span::styled(
                            " Waiting for authentication... (completes automatically from device)",
                            bold,
                        )));
                    } else {
                        if let Some(phone) = phone_url {
                            l.push(Line::from(""));
                            l.push(Line::from(vec![
                                Span::styled(" Cross-Device / Phone Sign-in Portal: ", bold),
                                Span::styled(phone.as_str(), Style::default().fg(Color::Yellow)),
                            ]));
                            l.push(Line::from(Span::styled(" • Open on any device (laptop, tablet, phone) to sign in directly; Agent Control completes automatically.", dim)));
                        }

                        l.push(Line::from(""));
                        l.push(Line::from(Span::styled(" Login Link", bold)));
                        l.push(Line::from(Span::styled(
                            url.as_str(),
                            Style::default().fg(Color::Cyan),
                        )));
                        l.push(Line::from(""));

                        let mut buttons = vec![
                            Span::raw(" "),
                            key(" [ Copy Link ] "),
                            Span::styled(" c / Ctrl+Y   ", dim),
                            key(" [ Show QR Code ] "),
                            Span::styled(" Tab / q", dim),
                        ];
                        if phone_url.is_some() {
                            buttons.push(Span::raw("   "));
                            buttons.push(key(" [ Copy Portal URL ] "));
                            buttons.push(Span::styled(" p", dim));
                        }
                        l.push(Line::from(buttons));
                        l.push(Line::from(""));
                        l.push(Line::from(Span::styled(
                            " Waiting for authentication...",
                            bold,
                        )));
                        l.push(Line::from(Span::styled(
                            " • Opened on this computer: completes automatically.",
                            dim,
                        )));
                        l.push(Line::from(Span::styled(
                            " • Opened on another device: after signing in, the browser shows an",
                            dim,
                        )));
                        l.push(Line::from(Span::styled("   error page at 127.0.0.1 — copy that page's full address and paste it here:", dim)));

                        // The pasted address contains a one-time code: never shown in clear.
                        let shown = if paste.is_empty() {
                            String::new()
                        } else {
                            format!("•••••••• ({} chars)", paste.chars().count())
                        };
                        l.push(Line::from(vec![
                            Span::styled(" > ", Style::default().fg(Color::Cyan)),
                            Span::styled(shown, bold),
                            Span::styled("█", Style::default().fg(Color::Cyan)),
                        ]));
                        if let Some(n) = notice {
                            let color = if n.starts_with("Not accepted")
                                || n.starts_with("Could not")
                                || n.contains("no longer")
                            {
                                Color::Yellow
                            } else {
                                Color::Green
                            };
                            l.push(Line::from(Span::styled(
                                format!(" {n}"),
                                Style::default().fg(color),
                            )));
                        }
                    }

                    l.push(Line::from(""));
                    l.push(Line::from(format!(
                        " Link expires in: {:02}:{:02}  (single use)",
                        left / 60,
                        left % 60
                    )));
                    l.push(Line::from(vec![
                        key(" Enter "),
                        Span::raw(" Submit address   "),
                        key(" Esc "),
                        Span::raw(" Cancel"),
                    ]));
                    (" Add Antigravity Account ", Color::Cyan, l)
                }
                AgyAddStep::Waiting {
                    url,
                    browser_opened,
                    deadline,
                } => {
                    let left = deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_secs();
                    let mut l = vec![Line::from("")];
                    if url.is_empty() {
                        l.push(Line::from(" Preparing secure login..."));
                    } else if *browser_opened {
                        l.push(Line::from(Span::styled(
                            " Waiting for browser authentication...",
                            bold,
                        )));
                        l.push(Line::from(Span::styled(
                            " Complete the Google sign-in in your browser.",
                            dim,
                        )));
                    } else {
                        l.push(Line::from(Span::styled(
                            " Unable to open your default browser.",
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )));
                        l.push(Line::from(""));
                        l.push(Line::from(" Open this URL manually:"));
                        l.push(Line::from(Span::styled(
                            format!(" {url}"),
                            Style::default().fg(Color::Cyan),
                        )));
                        l.push(Line::from(Span::styled(
                            " Login completes automatically when the browser returns.",
                            dim,
                        )));
                    }
                    l.push(Line::from(""));
                    l.push(Line::from(format!(
                        " Time remaining: {:02}:{:02}",
                        left / 60,
                        left % 60
                    )));
                    l.push(Line::from(""));
                    l.push(Line::from(vec![key(" Esc "), Span::raw(" Cancel")]));
                    (" Antigravity Login ", Color::Cyan, l)
                }
                AgyAddStep::Success { email, .. } => {
                    let mut l = vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            " ✓ Login successful",
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                        )),
                        Line::from(""),
                        Line::from(format!(" Account:  {label}")),
                    ];
                    if let Some(e) = email {
                        l.push(Line::from(format!(" Google:   {e}")));
                    }
                    l.push(Line::from(" Provider: Antigravity"));
                    l.push(Line::from(vec![
                        Span::raw(" Status:   "),
                        Span::styled("● Ready", Style::default().fg(Color::Green)),
                    ]));
                    l.push(Line::from(""));
                    l.push(Line::from(vec![key(" Enter "), Span::raw(" Continue")]));
                    (" Antigravity Account Added ", Color::Green, l)
                }
                AgyAddStep::Failed { reason } => (
                    " Antigravity Login Failed ",
                    Color::Red,
                    vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            " ✗ Login failed",
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        )),
                        Line::from(""),
                        Line::from(" The account was not added."),
                        Line::from(""),
                        Line::from(format!(" Reason: {reason}")),
                        Line::from(""),
                        Line::from(vec![
                            key("  r  "),
                            Span::raw(" Retry       "),
                            key(" Esc "),
                            Span::raw(" Cancel"),
                        ]),
                    ],
                ),
            };
            let area = if matches!(step, AgyAddStep::Link { .. }) {
                centered_rect_min(86, 90, 60, 28, f.area())
            } else {
                centered_rect(64, 45, f.area())
            };
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(color))
                .title(Span::styled(
                    title,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ));
            f.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                area,
            );
        }

        Modal::StartSession(form) => super::start_session::render(f, app, form),

        Modal::ConfirmRemoveAccount {
            label,
            provider,
            active_sessions,
            ..
        } => {
            let area = centered_rect(64, 32, f.area());
            f.render_widget(Clear, area);
            let title = if provider == "agy" {
                " Remove Antigravity Account "
            } else {
                " Remove Account "
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red))
                .title(Span::styled(
                    title,
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            let dim = Style::default().fg(Color::DarkGray);
            let mut lines = vec![Line::from("")];
            if *active_sessions > 0 {
                lines.extend([
                    Line::from(Span::styled(
                        format!("Cannot remove \"{label}\"."),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        format!("Active sessions: {active_sessions}"),
                        Style::default().fg(Color::Yellow),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Stop the session first before removing this account.",
                        dim,
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "  [Esc] Close  ",
                        Style::default().fg(Color::Black).bg(Color::DarkGray),
                    )),
                ]);
            } else {
                lines.extend([
                    Line::from(Span::styled(
                        format!("Remove account \"{label}\"?"),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "This will remove the account from Agent Control.",
                        dim,
                    )),
                    Line::from(Span::styled(
                        if provider == "agy" {
                            "Saved Antigravity credentials will be deleted."
                        } else {
                            "The account record will be deleted."
                        },
                        dim,
                    )),
                    Line::from(Span::styled(
                        "The account cannot be used for new sessions.",
                        dim,
                    )),
                    Line::from(""),
                    Line::from(vec![
                        Span::styled(
                            "  [Enter] Remove  ",
                            Style::default()
                                .fg(Color::White)
                                .bg(Color::Red)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw("     "),
                        Span::styled(
                            "  [Esc] Cancel  ",
                            Style::default().fg(Color::Black).bg(Color::DarkGray),
                        ),
                    ]),
                ]);
            }
            let p = Paragraph::new(lines)
                .block(block)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true });
            f.render_widget(p, area);
        }

        Modal::ConfirmRemoveSession { session_id } => {
            let area = centered_rect(52, 20, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red))
                .title(Span::styled(
                    " Confirm Remove Session ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));

            let lines = vec![
                Line::from(Span::styled(
                    format!("Permanently remove session {}?", session_id.0),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "This will stop active processes, free workspaces, and purge the session.",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "  [y/Enter] Confirm Remove  ",
                        Style::default()
                            .fg(Color::White)
                            .bg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("     "),
                    Span::styled(
                        "  [n/Esc] Cancel  ",
                        Style::default().fg(Color::Black).bg(Color::DarkGray),
                    ),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .alignment(Alignment::Center);
            f.render_widget(p, area);
        }

        Modal::FilterActivity { input } => {
            let area = centered_rect(55, 20, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Filter Activity Events ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let lines = vec![
                Line::from(Span::styled(
                    "Enter filter string (matches session ID, event kind, or actor):",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "Filter: ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        input,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("█", Style::default().fg(Color::Cyan)),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "[Enter] Apply Filter",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("    "),
                    Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
                ]),
            ];

            let p = Paragraph::new(lines).block(block);
            f.render_widget(p, area);
        }

        Modal::Help => {
            let area = centered_rect_min(75, 75, 70, 24, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(Span::styled(
                    " Agent Control TUI — Help & Shortcuts ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));

            let detach_k = app.user_settings.keybindings.get("detach_session");
            let split_k = app.user_settings.keybindings.get("toggle_split");
            let switch_k = app.user_settings.keybindings.get("switch_split_focus");
            let fs_k = app.user_settings.keybindings.get("toggle_fullscreen");
            let cmd_k = app.user_settings.keybindings.get("command_palette");
            let url_k = app.user_settings.keybindings.get("url_picker");
            let new_k = app.user_settings.keybindings.get("new_session");
            let ref_k = app.user_settings.keybindings.get("refresh");
            let quit_k = app.user_settings.keybindings.get("quit");

            let lines = vec![
                Line::from(Span::styled("Navigation & Tabs:", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))),
                Line::from("  1 - 6             Switch tabs (1:Dashboard, 2:Sessions, 3:Accounts, 4:Activity, 5:Agents, 6:Settings)"),
                Line::from("  Tab / BackTab     Cycle next/previous tab"),
                Line::from("  ↑ / ↓, j / k      Navigate items / table rows"),
                Line::from(format!("  {quit_k:<17} Quit Agent Control TUI")),
                Line::from(format!("  {ref_k:<17} Refresh daemon state and sessions")),
                Line::from("  Shift+P           Open session presets picker"),
                Line::from("  ?                 Open this help modal"),
                Line::from(""),
                Line::from(Span::styled("Session Terminal View:", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))),
                Line::from(format!("  {detach_k:<17} Detach from terminal view back to tabs")),
                Line::from(format!("  {split_k:<17} Toggle side-by-side terminal split pane (also Ctrl+\\)")),
                Line::from(format!("  {switch_k:<17} Switch active focus between split panes")),
                Line::from(format!("  {fs_k:<17} Toggle edge-to-edge distraction-free fullscreen terminal")),
                Line::from(format!("  {cmd_k:<17} Open Command Palette in session (also F1)")),
                Line::from(format!("  {url_k:<17} Extract and browse URLs / hyperlinks")),
                Line::from("  Shift/Ctrl+Enter  Insert newline in prompt without submitting"),
                Line::from("  Ctrl+Shift+C      Copy selected text to system clipboard (OSC 52)"),
                Line::from("  PgUp / PgDn       Scroll session transcript (or Shift/Alt+↑/↓)"),
                Line::from("  ↑ / ↓             Navigate prompt draft history"),
                Line::from("  Ctrl+C            Cancel current prompt draft / send SIGINT"),
                Line::from("  Ctrl+L            Clear virtual terminal buffer"),
                Line::from(""),
                Line::from(Span::styled("Scrollback & Visual Selection Modes:", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))),
                Line::from("  k / j, u / d      Scroll 1 line / 10 lines up and down"),
                Line::from("  g / G, Home/End   Jump to top of buffer / snap back to live bottom"),
                Line::from("  /                 Search scrollback (n/N for next/previous match)"),
                Line::from("  v                 Start visual text selection (move cursor with hjkl/arrows)"),
                Line::from("  y                 Yank/copy highlighted selection to clipboard"),
                Line::from("  Esc / q           Exit scroll/search/selection mode and return to live"),
                Line::from(""),
                Line::from(Span::styled("Session Management (in Sessions Tab):", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))),
                Line::from(format!("  {new_k:<17} Launch new agent or shell session")),
                Line::from("  Enter / t         Open selected session full terminal"),
                Line::from("  s                 Steer session (inject instruction modal)"),
                Line::from("  p / Space         Pause / Resume running session"),
                Line::from("  w                 Switch account modal"),
                Line::from("  x                 Stop running session"),
                Line::from("  d / Delete        Remove session"),
                Line::from(""),
                Line::from(Span::styled("Keybinding Remapping:", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))),
                Line::from("  Go to Settings (Tab 6) ▸ Keybindings to customize any shortcut. Changes persist to settings.json."),
                Line::from(""),
                Line::from(Span::styled("Press Esc or Enter to close this help window.", Style::default().fg(Color::DarkGray))),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::SwitchAccount {
            session_id,
            agent_type,
            current_account_id: _,
            current_account_label,
            options,
            selected_index,
            step,
        } => match step {
            crate::app::SwitchModalStep::SelectAccount => {
                let area = centered_rect(70, 50, f.area());
                f.render_widget(Clear, area);

                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(Span::styled(
                        format!(
                            " Switch Account — Session: {} ({}) ",
                            session_id.0, agent_type
                        ),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ));

                let mut lines = vec![
                    Line::from(vec![
                        Span::styled("Current Account: ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            current_account_label.as_str(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(Span::styled(
                        "Select target account for this session:",
                        Style::default().fg(Color::DarkGray),
                    )),
                    Line::from(""),
                ];

                if options.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "No compatible accounts found for this agent type.",
                        Style::default().fg(Color::Red),
                    )));
                } else {
                    for (i, opt) in options.iter().enumerate() {
                        let is_sel = i == *selected_index;
                        let prefix = if is_sel { " > " } else { "   " };
                        let load_str = format!("{}/{}", opt.active_sessions, opt.concurrency_cap);

                        let (status_span, line_style) = if !opt.usable {
                            let reason = opt.reason.as_deref().unwrap_or("Unavailable");
                            (
                                Span::styled(
                                    format!("[Unavailable: {reason}]"),
                                    Style::default().fg(Color::Red),
                                ),
                                if is_sel {
                                    Style::default().bg(Color::Rgb(50, 20, 20))
                                } else {
                                    Style::default().fg(Color::DarkGray)
                                },
                            )
                        } else {
                            (
                                Span::styled("[Available]", Style::default().fg(Color::Green)),
                                if is_sel {
                                    Style::default().bg(Color::Rgb(30, 40, 60))
                                } else {
                                    Style::default()
                                },
                            )
                        };

                        lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("{:<18}", opt.label),
                                line_style.fg(Color::White).add_modifier(Modifier::BOLD),
                            ),
                            Span::raw("  "),
                            Span::styled(
                                format!("{:<10}", opt.provider),
                                line_style.fg(Color::Gray),
                            ),
                            Span::raw("  "),
                            Span::styled(
                                format!("Load: {:<6}", load_str),
                                line_style.fg(Color::Yellow),
                            ),
                            Span::raw("  "),
                            status_span,
                        ]));
                    }
                }

                lines.push(Line::from(""));
                lines.push(Line::from(vec![
                    Span::styled("[↑/↓] Select Account", Style::default().fg(Color::Cyan)),
                    Span::raw("   "),
                    Span::styled(
                        "[Enter] Choose Account",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("   "),
                    Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
                ]));

                let p = Paragraph::new(lines).block(block);
                f.render_widget(p, area);
            }

            crate::app::SwitchModalStep::ConfirmRestart {
                target_account_id: _,
                target_account_label,
                reason,
            } => {
                let area = centered_rect(65, 45, f.area());
                f.render_widget(Clear, area);

                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(Span::styled(
                        " Confirm Account Switch & Session Hand-Off ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ));

                let lines = vec![
                    Line::from(Span::styled(
                        "Switch session from:",
                        Style::default().fg(Color::DarkGray),
                    )),
                    Line::from(Span::styled(
                        format!("  {}", current_account_label),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled("to:", Style::default().fg(Color::DarkGray))),
                    Line::from(Span::styled(
                        format!("  {}", target_account_label),
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        reason.as_str(),
                        Style::default().fg(Color::Yellow),
                    )),
                    Line::from(Span::styled(
                        "• Workspace will be preserved.",
                        Style::default().fg(Color::White),
                    )),
                    Line::from(Span::styled(
                        "• Process-local context cannot be preserved.",
                        Style::default().fg(Color::Yellow),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "A replacement session will be spawned and linked.",
                        Style::default().fg(Color::DarkGray),
                    )),
                    Line::from(""),
                    Line::from(vec![
                        Span::styled(
                            "  [y/Enter] Confirm Hand-off  ",
                            Style::default()
                                .fg(Color::Black)
                                .bg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw("     "),
                        Span::styled(
                            "  [n/Esc] Cancel  ",
                            Style::default().fg(Color::White).bg(Color::DarkGray),
                        ),
                    ]),
                ];

                let p = Paragraph::new(lines)
                    .block(block)
                    .alignment(Alignment::Center);
                f.render_widget(p, area);
            }
        },

        Modal::AddAccount {
            label,
            provider,
            auth_method,
            token,
            active_field,
        } => {
            let area = centered_rect(70, 60, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Add New Account ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let normal_style = Style::default().fg(Color::White);
            let active_border = |active: bool| {
                if active {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                }
            };

            let label_display = if label.is_empty() {
                Span::styled(
                    "(e.g. Personal Google, Work Account)",
                    Style::default().fg(Color::DarkGray),
                )
            } else {
                Span::styled(label.as_str(), normal_style)
            };

            let provider_display = Span::styled(
                format!(
                    "{} (press Space or a/c/p to change: agy, claude, pty)",
                    provider
                ),
                if *active_field == 1 {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    normal_style
                },
            );

            // Auth method options
            let m0_style = if *auth_method == 0 {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let m1_style = if *auth_method == 1 {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let m2_style = if *auth_method == 2 {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            let (m0_label, m1_label, m2_label) = match provider.as_str() {
                "claude" => ("1: OAuth Profile", "2: API Key", "3: N/A"),
                "pty" => ("1: N/A", "2: Token / Key", "3: Host-managed"),
                _ => (
                    "1: Browser Sign-in",
                    "2: Token / Key",
                    "3: Detected Session",
                ),
            };

            let mut lines = vec![
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 0 { "> " } else { "  " },
                        active_border(*active_field == 0),
                    ),
                    Span::styled(
                        "Account Name: ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    label_display,
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 1 { "> " } else { "  " },
                        active_border(*active_field == 1),
                    ),
                    Span::styled(
                        "Provider:     ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    provider_display,
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 2 { "> " } else { "  " },
                        active_border(*active_field == 2),
                    ),
                    Span::styled(
                        "Auth Method:  ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        if *auth_method == 0 {
                            format!("[● {m0_label}] ")
                        } else {
                            format!("[○ {m0_label}] ")
                        },
                        m0_style,
                    ),
                    Span::styled(
                        if *auth_method == 1 {
                            format!("[● {m1_label}] ")
                        } else {
                            format!("[○ {m1_label}] ")
                        },
                        m1_style,
                    ),
                    Span::styled(
                        if *auth_method == 2 {
                            format!("[● {m2_label}]")
                        } else {
                            format!("[○ {m2_label}]")
                        },
                        m2_style,
                    ),
                ]),
            ];

            if *active_field == 2 {
                lines.push(Line::from(vec![
                    Span::styled("                ", Style::default()),
                    Span::styled(
                        "(Press 1/2/3, Left/Right, or Space to toggle method)",
                        Style::default().fg(Color::Yellow),
                    ),
                ]));
            }

            lines.push(Line::from(""));

            match *auth_method {
                0 => {
                    if provider == "agy" {
                        lines.push(Line::from(vec![
                            Span::styled("  Google Sign-in:  ", Style::default().fg(Color::DarkGray)),
                            Span::styled(
                                "Press [Enter] to sign in with Google in your browser. The account is added only after login succeeds.",
                                Style::default()
                                    .fg(Color::Yellow)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                        lines.push(Line::from(vec![Span::styled(
                            "                   Headless machine? Use: ac login --cli",
                            Style::default().fg(Color::DarkGray),
                        )]));
                    } else if provider == "claude" {
                        lines.push(Line::from(vec![
                            Span::styled("  OAuth Profile:   ", Style::default().fg(Color::DarkGray)),
                            Span::styled(
                                "Creates an isolated CLAUDE_CONFIG_DIR profile. Press [Enter] to save, then run `claude /login` in a session.",
                                Style::default()
                                    .fg(Color::Yellow)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled("  Browser Sign-in: ", Style::default().fg(Color::DarkGray)),
                            Span::styled(
                                "Not supported for Generic PTY. Choose Token / Key (2) or Host-managed (3).",
                                Style::default().fg(Color::Red),
                            ),
                        ]));
                    }
                }
                1 => {
                    let token_display = if token.is_empty() {
                        Span::styled(
                            "(Paste API token or access token here)",
                            Style::default().fg(Color::DarkGray),
                        )
                    } else {
                        Span::styled(token.as_str(), normal_style)
                    };

                    let hint = match provider.as_str() {
                        "claude" => "  Anthropic Key:   Enter API key (saved to credentials/claude_<id>.json, 0600)",
                        "agy" => "  Antigravity:     Press [Enter] to open the Google sign-in wizard",
                        _ => "  API Token:       Enter API token or service key (saved to credentials/pty_<id>.json, 0600)",
                    };
                    lines.push(Line::from(vec![Span::styled(
                        hint,
                        Style::default().fg(Color::DarkGray),
                    )]));
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled(
                            if *active_field == 3 { "> " } else { "  " },
                            active_border(*active_field == 3),
                        ),
                        Span::styled(
                            "Token / Key:  ",
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        token_display,
                    ]));
                }
                _ => {
                    if provider == "pty" {
                        lines.push(Line::from(vec![
                            Span::styled(
                                "  Host-managed:    ",
                                Style::default().fg(Color::DarkGray),
                            ),
                            Span::styled(
                                "Uses host shell environment (ref:none, no credential file stored). Press [Enter] to register.",
                                Style::default().fg(Color::Green),
                            ),
                        ]));
                    } else if provider == "claude" {
                        lines.push(Line::from(vec![
                            Span::styled(
                                "  Detected Session:",
                                Style::default().fg(Color::DarkGray),
                            ),
                            Span::styled(
                                " Not supported for Claude Code. Choose OAuth Profile (1) or API Key (2).",
                                Style::default().fg(Color::Red),
                            ),
                        ]));
                    } else {
                        let detected = ac_core::agy_auth::detect_local_login();
                        if let Some((identity, _)) = detected {
                            lines.push(Line::from(vec![
                                Span::styled(
                                    "  Local Session:   ",
                                    Style::default().fg(Color::DarkGray),
                                ),
                                Span::styled(
                                    format!(
                                        "Found ~/.gemini/antigravity-cli session ({})",
                                        identity
                                    ),
                                    Style::default().fg(Color::Green),
                                ),
                            ]));
                            lines.push(Line::from(""));
                            lines.push(Line::from(vec![Span::styled(
                                "                   Press [Enter] to import and link this session.",
                                Style::default().fg(Color::Yellow),
                            )]));
                        } else {
                            lines.push(Line::from(vec![
                                Span::styled(
                                    "  Local Session:   ",
                                    Style::default().fg(Color::DarkGray),
                                ),
                                Span::styled(
                                    "No valid local agy login found. Use browser sign-in.",
                                    Style::default().fg(Color::Red),
                                ),
                            ]));
                        }
                    }
                }
            }

            lines.push(Line::from(""));
            lines.push(Line::from(
                "────────────────────────────────────────────────────────────────────────",
            ));
            lines.push(Line::from(Span::styled(
                " [Enter] Save / Continue  |  [Tab/↓] Next  |  [Ctrl+O] Google Login  |  [Esc] Cancel ",
                Style::default().fg(Color::DarkGray),
            )));

            let p = Paragraph::new(lines).block(block);
            f.render_widget(p, area);
        }

        Modal::NewSession {
            account_index,
            session_name,
            active_field,
        } => {
            let area = centered_rect(65, 35, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Green))
                .title(Span::styled(
                    " Launch New Agent Session ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));

            let acct_label = if app.accounts.is_empty() {
                "No accounts available (will use default)".to_string()
            } else {
                let idx = *account_index % app.accounts.len();
                let a = &app.accounts[idx];
                format!("< {} ({}) >", a.label, a.provider)
            };

            let f0_style = if *active_field == 0 {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let f1_style = if *active_field == 1 {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };

            let lines = vec![
                Line::from(Span::styled(
                    "Configure agent session parameters:",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 0 {
                            "> 1. Account:      "
                        } else {
                            "  1. Account:      "
                        },
                        f0_style,
                    ),
                    Span::styled(acct_label, f0_style),
                    Span::styled(
                        if *active_field == 0 {
                            "  (use ←/→ or Space to switch)"
                        } else {
                            ""
                        },
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 1 {
                            "> 2. Session Name: "
                        } else {
                            "  2. Session Name: "
                        },
                        f1_style,
                    ),
                    Span::styled(session_name, f1_style),
                    Span::styled(
                        if *active_field == 1 { "█" } else { "" },
                        Style::default().fg(Color::Yellow),
                    ),
                ]),
                Line::from(""),
                Line::from(Span::styled(
                    "ℹ Task prompt will be provided interactively when the terminal opens.",
                    Style::default().fg(Color::Cyan),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "─────────────────────────────────────────────────────────────────",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(vec![
                    Span::styled(
                        "[Enter] Launch & Open Terminal",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("    "),
                    Span::styled("[Tab/↓] Switch Field", Style::default().fg(Color::Cyan)),
                    Span::raw("    "),
                    Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::CommandPalette {
            session_id,
            selected_index,
        } => {
            let area = centered_rect(50, 45, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Agent Control ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let items = [
                "Pause Session",
                "Resume Session",
                "Switch Account",
                "Stop Session",
                "Remove Session",
                "Session Information",
                "View Events",
                "Copy Session ID",
                "Return to Sessions",
                "Apply / Launch Preset",
            ];

            let mut lines = vec![
                Line::from(vec![
                    Span::styled("Session: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        &session_id.0,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(Span::styled(
                    "───────────────────────────────────────────────",
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            for (idx, item) in items.iter().enumerate() {
                if idx == *selected_index {
                    lines.push(Line::from(vec![
                        Span::styled(
                            " > ",
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" {item} "),
                            Style::default()
                                .fg(Color::Black)
                                .bg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                } else {
                    lines.push(Line::from(vec![
                        Span::styled("   ", Style::default()),
                        Span::styled(*item, Style::default().fg(Color::White)),
                    ]));
                }
            }

            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "↑↓ Select   Enter Execute   Esc Close",
                Style::default().fg(Color::DarkGray),
            )));

            let p = Paragraph::new(lines).block(block);
            f.render_widget(p, area);
        }

        Modal::Approval {
            interaction_id: _,
            tool_name,
            prompt,
        } => {
            let area = centered_rect(65, 30, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(Span::styled(
                    " Agent Control: Approval Required ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));

            let detail = tool_name.as_deref().unwrap_or(prompt.as_str());
            let lines = vec![
                Line::from(Span::styled(
                    "Agent requested permission to execute:",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "  $ ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        detail,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "  [a] Approve  ",
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("     "),
                    Span::styled(
                        "  [d] Deny  ",
                        Style::default()
                            .fg(Color::White)
                            .bg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("     "),
                    Span::styled(
                        "  [Esc] Back  ",
                        Style::default().fg(Color::Black).bg(Color::DarkGray),
                    ),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .alignment(Alignment::Center);
            f.render_widget(p, area);
        }

        Modal::SessionInfo { session_id } => {
            let area = centered_rect(65, 48, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    format!(" Session Information: {} ", session_id.0),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let session = app.sessions.iter().find(|s| &s.id == session_id);
            let lines = if let Some(s) = session {
                let acct_label = app.account_label(s.account_id.as_ref());
                let proj = s
                    .project_id
                    .as_ref()
                    .map(|p| p.0.as_str())
                    .unwrap_or("None");
                let ws = s
                    .workspace_id
                    .as_ref()
                    .map(|w| w.0.as_str())
                    .unwrap_or("None");
                let created = s.created_at.format("%Y-%m-%d %H:%M:%S UTC").to_string();
                let updated = s.updated_at.format("%Y-%m-%d %H:%M:%S UTC").to_string();

                vec![
                    Line::from(vec![
                        Span::styled("State:        ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            format!("{}", s.state),
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(vec![
                        Span::styled("Agent Type:   ", Style::default().fg(Color::DarkGray)),
                        Span::styled(&s.agent_type, Style::default().fg(Color::White)),
                    ]),
                    Line::from(vec![
                        Span::styled("Account:      ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            acct_label,
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(vec![
                        Span::styled("Project:      ", Style::default().fg(Color::DarkGray)),
                        Span::styled(proj, Style::default().fg(Color::White)),
                    ]),
                    Line::from(vec![
                        Span::styled("Workspace:    ", Style::default().fg(Color::DarkGray)),
                        Span::styled(ws, Style::default().fg(Color::Cyan)),
                    ]),
                    Line::from(vec![
                        Span::styled("Task Goal:    ", Style::default().fg(Color::DarkGray)),
                        Span::styled(&s.task_description, Style::default().fg(Color::White)),
                    ]),
                    Line::from(vec![
                        Span::styled("Restarts:     ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            format!("{}", s.restart_count),
                            Style::default().fg(Color::White),
                        ),
                    ]),
                    Line::from(vec![
                        Span::styled("Created:      ", Style::default().fg(Color::DarkGray)),
                        Span::styled(created, Style::default().fg(Color::DarkGray)),
                    ]),
                    Line::from(vec![
                        Span::styled("Updated:      ", Style::default().fg(Color::DarkGray)),
                        Span::styled(updated, Style::default().fg(Color::DarkGray)),
                    ]),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Press [Esc] or [Enter] to return to terminal",
                        Style::default().fg(Color::Cyan),
                    )),
                ]
            } else {
                vec![Line::from("Session not found.")]
            };

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::RegisterProject {
            name,
            repo_path,
            policy_index,
            active_field,
            error,
        } => {
            let area = centered_rect(64, 45, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Register Project ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let pol_str = crate::app::REGISTER_PROJECT_POLICIES
                .get(*policy_index)
                .map(|(_, label)| *label)
                .unwrap_or(crate::app::REGISTER_PROJECT_POLICIES[0].1);

            let dim = Style::default().fg(Color::DarkGray);
            let lbl = |f_idx: usize, text: &'static str| {
                Span::styled(
                    text,
                    if *active_field == f_idx {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    },
                )
            };
            let cursor = |f_idx: usize| {
                if *active_field == f_idx {
                    "█"
                } else {
                    ""
                }
            };

            let mut lines = vec![
                Line::from(""),
                Line::from(vec![Span::raw(" "), lbl(0, "Project Name")]),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 0 { " > " } else { "   " },
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled(
                        if name.is_empty() {
                            "(enter name)"
                        } else {
                            name
                        },
                        if name.is_empty() {
                            dim
                        } else {
                            Style::default().fg(Color::White)
                        },
                    ),
                    Span::styled(cursor(0), Style::default().fg(Color::Cyan)),
                ]),
                Line::from(""),
                Line::from(vec![Span::raw(" "), lbl(1, "Repository Path")]),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 1 { " > " } else { "   " },
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled(
                        if repo_path.is_empty() {
                            "(e.g. /home/user/myproject or ~/myproject)"
                        } else {
                            repo_path
                        },
                        if repo_path.is_empty() {
                            dim
                        } else {
                            Style::default().fg(Color::White)
                        },
                    ),
                    Span::styled(cursor(1), Style::default().fg(Color::Cyan)),
                ]),
                Line::from(""),
                Line::from(vec![Span::raw(" "), lbl(2, "Workspace Policy")]),
                Line::from(vec![
                    Span::styled(
                        if *active_field == 2 { " > " } else { "   " },
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled(
                        pol_str,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        if *active_field == 2 {
                            "   ←/→ cycle"
                        } else {
                            ""
                        },
                        dim,
                    ),
                ]),
                Line::from(""),
            ];

            if let Some(e) = error {
                lines.push(Line::from(Span::styled(
                    format!(" Error: {e}"),
                    Style::default().fg(Color::Red),
                )));
                lines.push(Line::from(""));
            }

            let b0_sel = *active_field == 3;
            let b1_sel = *active_field == 4;
            lines.push(Line::from(vec![
                Span::raw("             "),
                Span::styled(
                    "[ Register ]",
                    if b0_sel {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    },
                ),
                Span::raw("    "),
                Span::styled(
                    "[ Cancel ]",
                    if b1_sel {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    },
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " Tab/↑↓ field  ←/→ option  Enter submit  Esc cancel",
                dim,
            )));

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::ConfirmRemoveProject {
            project_id: _,
            name,
        } => {
            let area = centered_rect(56, 20, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red))
                .title(Span::styled(
                    " Remove Project ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));

            let lines = vec![
                Line::from(""),
                Line::from(Span::styled(
                    format!(" Remove project '{name}' from Agent Control?"),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    " This removes the project from the registry.",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(Span::styled(
                    " Repository files on disk will NOT be deleted.",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "[Enter/y] Remove",
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("    "),
                    Span::styled("[Esc/n] Cancel", Style::default().fg(Color::DarkGray)),
                ]),
            ];

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::SetDefaultWorkingDir { input, error } => {
            let area = centered_rect(64, 22, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Set Default Working Directory ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let mut lines = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Enter directory path (~ and absolute paths supported):",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "> ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        input,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("█", Style::default().fg(Color::Cyan)),
                ]),
                Line::from(""),
            ];

            if let Some(e) = error {
                lines.push(Line::from(Span::styled(
                    format!(" Error: {e}"),
                    Style::default().fg(Color::Red),
                )));
                lines.push(Line::from(""));
            }

            lines.push(Line::from(vec![
                Span::styled(
                    "[Enter] Save",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("    "),
                Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
            ]));

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }

        Modal::UrlPicker {
            session_id,
            urls,
            selected_index,
        } => {
            let area = centered_rect(70, 50, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " URL & Hyperlink Picker ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let mut lines = vec![
                Line::from(vec![
                    Span::styled("Session: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        &session_id.0,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            " ({} link{})",
                            urls.len(),
                            if urls.len() == 1 { "" } else { "s" }
                        ),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
                Line::from(Span::styled(
                    "─────────────────────────────────────────────────────────────",
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            let max_visible = area.height.saturating_sub(6) as usize;
            let start = if urls.len() <= max_visible || *selected_index < max_visible / 2 {
                0
            } else {
                (*selected_index + 1).saturating_sub(max_visible)
            };
            let end = (start + max_visible).min(urls.len());

            for (i, url) in urls.iter().enumerate().skip(start).take(end - start) {
                let max_url_len = area.width.saturating_sub(8) as usize;
                let display_url = if url.chars().count() > max_url_len && max_url_len > 3 {
                    crate::app::truncate_chars_end(url, max_url_len, "...")
                } else {
                    url.clone()
                };

                if i == *selected_index {
                    lines.push(Line::from(vec![
                        Span::styled(
                            " > ",
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" {display_url} "),
                            Style::default()
                                .fg(Color::Black)
                                .bg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                } else {
                    lines.push(Line::from(vec![
                        Span::styled("   ", Style::default()),
                        Span::styled(
                            display_url,
                            Style::default()
                                .fg(Color::Blue)
                                .add_modifier(Modifier::UNDERLINED),
                        ),
                    ]));
                }
            }

            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "↑↓/j/k Select   Enter Open browser   y Copy URL   Esc Close",
                Style::default().fg(Color::DarkGray),
            )));

            let p = Paragraph::new(lines).block(block);
            f.render_widget(p, area);
        }
        Modal::ChangeKeybind {
            action_name,
            action_label,
            current_key,
        } => {
            let area = centered_rect_min(50, 30, 56, 12, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(Span::styled(
                    format!(" ⌨ Remap Keybind: {action_label} "),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));

            let def = ac_core::settings::KeybindingsConfig::default_for_action(action_name);

            let lines = vec![
                Line::from(vec![
                    Span::styled("Action: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        action_label,
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" ({action_name})"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Current Key: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!(" [{current_key}] "),
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("  Default: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(format!("[{def}]"), Style::default().fg(Color::White)),
                ]),
                Line::from(""),
                Line::from(Span::styled(
                    "▶ Press any key or key combination now (e.g. Ctrl+K, Alt+X, F3, etc.)",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Special controls:",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(vec![
                    Span::styled(
                        "  • Esc            ",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "Cancel and keep current keybind",
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(
                        "  • Backspace/Del  ",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("Reset to default ({def})"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
            ];

            let p = Paragraph::new(lines).block(block);
            f.render_widget(p, area);
        }

        Modal::PresetPicker { selected_index } => {
            let area = centered_rect_min(68, 55, 62, 16, f.area());
            f.render_widget(Clear, area);

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Span::styled(
                    " Session Presets ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));

            let dim = Style::default().fg(Color::DarkGray);
            let mut lines = vec![
                Line::from(Span::styled(
                    "Select a preset to launch immediately or apply to Start Session:",
                    dim,
                )),
                Line::from(Span::styled(
                    "─────────────────────────────────────────────────────────────",
                    dim,
                )),
            ];

            if app.presets.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    " No presets saved. Create one with `ac preset create <NAME>`.",
                    Style::default().fg(Color::Yellow),
                )));
            } else {
                for (idx, preset) in app.presets.iter().enumerate() {
                    let sel = idx == *selected_index;
                    let sb = if preset.sandbox.as_ref().is_some_and(|s| s.enabled) {
                        "sandbox"
                    } else {
                        "direct"
                    };
                    let summary = format!(
                        "{:<18} {:<8} {:<13} [{}]",
                        preset.name,
                        preset.agent_type,
                        preset.execution_mode.label(),
                        sb
                    );
                    if sel {
                        lines.push(Line::from(vec![
                            Span::styled(
                                " > ",
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!(" {summary} "),
                                Style::default()
                                    .fg(Color::Black)
                                    .bg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                        if let Some(ref desc) = preset.description {
                            lines.push(Line::from(Span::styled(format!("     {desc}"), dim)));
                        }
                    } else {
                        lines.push(Line::from(vec![
                            Span::raw("   "),
                            Span::styled(summary, Style::default().fg(Color::White)),
                        ]));
                    }
                }
            }

            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "↑↓/j/k Select   Enter Launch Preset   a Apply to Form   Esc Close",
                dim,
            )));

            let p = Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }
    }
}
