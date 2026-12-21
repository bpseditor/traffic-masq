use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

mod actions;
pub(crate) use actions::ActionBar;

/// The one look of a focused row, in lists, menus and forms alike. Solid
/// `SELECTED_BG` is reserved for tabs, buttons and the text cursor.
pub(crate) fn selected_row() -> Style {
    Style::default()
        .fg(theme::TEXT)
        .bg(theme::FOCUS_BG)
        .add_modifier(Modifier::BOLD)
}

/// Paint whole rows as focused. Colours set by the caller, such as a validation
/// error or the text cursor, stay visible.
pub(crate) fn focus_rows(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut line| {
            let rest = usize::from(width).saturating_sub(line.width());
            line.spans.push(Span::raw(" ".repeat(rest)));
            line.style = selected_row().patch(line.style);
            line
        })
        .collect()
}

/// Focus the rows that carry the `▶` marker.
pub(crate) fn highlight_focus(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .flat_map(|line| {
            let focused = line
                .spans
                .first()
                .is_some_and(|span| span.content.starts_with('▶'));
            if focused {
                focus_rows(vec![line], width)
            } else {
                vec![line]
            }
        })
        .collect()
}

/// Where saved daemon settings come from, and whether they are in use yet.
pub(crate) fn saved_state(override_active: bool, restart_required: bool) -> Line<'static> {
    let source = if override_active {
        "Saved here"
    } else {
        "From the configuration file"
    };
    if restart_required {
        Line::styled(
            format!("{source} · restart traffic-masqd to apply"),
            Style::default().fg(theme::WARN),
        )
    } else {
        Line::styled(
            format!("{source} · in use"),
            Style::default().fg(theme::MUTED),
        )
    }
}

/// Tell that a scrolled area has more rows, in the same words everywhere.
pub(crate) fn scroll_hint(offset: usize, max_offset: usize) -> Line<'static> {
    Line::styled(
        match (offset > 0, offset < max_offset) {
            (false, false) => "",
            (false, true) => "↓ more below",
            (true, false) => "↑ more above",
            (true, true) => "↑↓ more above and below",
        },
        Style::default().fg(theme::ACCENT),
    )
}

use super::theme;
use super::{active_sections, section_of_app, Screen, Section, TuiApp};

pub(crate) fn panel(title: &str) -> Block<'static> {
    Block::default()
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BORDER))
}

/// Bottom actions panel of a list screen. Tab moves focus between the list
/// and this panel, so its title names the key in both states.
pub(crate) fn actions_panel(focused: bool) -> Block<'static> {
    panel(if focused {
        "Actions · Tab or Esc to go back"
    } else {
        "Actions · Tab to select"
    })
}

/// Keep offline-save risks visible above editor fields, including while scrolling.
pub(crate) fn render_offline_intent_warning(frame: &mut ratatui::Frame<'_>, area: Rect) -> Rect {
    let lines = super::logs::wrap_log_message(
        "Warning: interface absent. Saved settings apply automatically when it returns, \
         without confirmation or automatic rollback. IP, routes, DHCP or Wi-Fi changes may disconnect you.",
        area.width as usize,
    );
    let height = lines.len().min(u16::MAX as usize) as u16;
    let warning = Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
        .style(Style::default().fg(theme::WARN));
    let regions = Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).split(area);
    frame.render_widget(warning, regions[0]);
    regions[1]
}

pub(crate) fn field_row(label: &str, selected: bool, base: Style) -> Line<'static> {
    let marker = if selected { "▶ " } else { "  " };
    let style = if selected {
        base.add_modifier(Modifier::BOLD)
    } else {
        base
    };
    Line::styled(format!("{marker}{label}"), style)
}

pub(crate) fn text_field_row(
    label: &str,
    value: &str,
    selected: bool,
    cursor: usize,
    editing: bool,
    base: Style,
) -> Line<'static> {
    let mut line = field_row(&format!("{label}: "), selected, base);
    let style = line.style;
    line.spans.extend(super::input::render_value_with_cursor(
        value,
        cursor,
        selected && editing,
        style,
    ));
    line
}

pub(crate) fn focused_lines_offset(lines: &[Line<'_>], height: u16) -> usize {
    lines
        .iter()
        .position(|line| line.spans.iter().any(|span| span.content.starts_with("▶ ")))
        .unwrap_or(0)
        .saturating_sub(height.saturating_sub(1) as usize)
}

#[derive(Debug, Default, Clone)]
pub(crate) struct UiLayout {
    pub(crate) input_enabled: bool,
    pub(crate) setup_button: Option<Rect>,
    pub(crate) dialog_max_scroll: u16,
    pub(crate) content_area: Option<Rect>,
    pub(crate) tabs: Vec<(Rect, Section)>,
    pub(crate) list_area: Option<Rect>,
    pub(crate) list_row_height: u16,
    pub(crate) list_count: usize,

    pub(crate) list_scroll_offset: usize,

    pub(crate) buttons: Vec<(Rect, usize)>,
}

impl UiLayout {
    /// Constrain every interactive region to the screen content viewport.
    /// Rendering may intentionally overflow a Paragraph and be clipped by
    /// ratatui, but invisible rows must never remain mouse-active in the
    /// header/footer or outside the terminal.
    pub(crate) fn clip_interactions(&mut self, bounds: Rect) {
        self.content_area = Some(bounds);
        self.buttons = self
            .buttons
            .drain(..)
            .filter_map(|(rect, slot)| intersect_rect(rect, bounds).map(|rect| (rect, slot)))
            .collect();

        if let Some(area) = self.list_area {
            let clipped = intersect_rect(area, bounds);
            if let Some(clipped) = clipped {
                let hidden_rows = clipped
                    .y
                    .saturating_sub(area.y)
                    .checked_div(self.list_row_height.max(1))
                    .unwrap_or(0) as usize;
                self.list_scroll_offset = self.list_scroll_offset.saturating_add(hidden_rows);
                self.list_area = Some(clipped);
            } else {
                self.list_area = None;
                self.list_count = 0;
            }
        }
    }
}

fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    (left < right && top < bottom).then(|| Rect::new(left, top, right - left, bottom - top))
}

pub(crate) fn point_in_rect(point: (u16, u16), rect: Rect) -> bool {
    let (x, y) = point;
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

pub(crate) fn section_at(tabs: &[(Rect, Section)], point: (u16, u16)) -> Option<Section> {
    tabs.iter()
        .find(|(rect, _)| point_in_rect(point, *rect))
        .map(|(_, section)| *section)
}

pub(crate) fn render_header(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    direct: bool,
) {
    let mode_label = if direct {
        "direct/recovery mode"
    } else {
        app.connected_endpoint.as_deref().unwrap_or("daemon")
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BORDER))
        .title(Line::from(vec![
            Span::styled(
                " traffic-masq ",
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[{mode_label}] "),
                Style::default().fg(theme::MUTED),
            ),
        ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if super::setup::available(app, direct) {
        let label = " g Setup ";
        let width = label.len() as u16;
        let rect = Rect::new(area.right() - width - 2, area.y, width, 1);
        frame.render_widget(
            Paragraph::new(label).style(Style::default().fg(theme::ACCENT)),
            rect,
        );
        app.ui.setup_button = Some(rect);
    }
    if let Some((label, color)) = super::pending_outcome::header_label(app) {
        let end = app
            .ui
            .setup_button
            .map_or(area.right().saturating_sub(2), |rect| rect.x);
        let width = (label.width() as u16).min(end.saturating_sub(area.x + 2));
        frame.render_widget(
            Paragraph::new(label).style(
                Style::default()
                    .fg(theme::SELECTED_FG)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(end - width, area.y, width, 1),
        );
    }
    let sections = active_sections(app.show_dhcp_client);
    let short = |section: &Section| match section {
        Section::Dashboard => "Dash",
        Section::Interfaces => "Ifaces",
        Section::Dhcp => "DHCP-S",
        Section::DhcpClient => "DHCP-C",
        Section::Router => "Route",
        Section::Vpn => "VPN",
        Section::Wifi => "Wi-Fi",
        Section::Settings => "Settings",
        Section::Log => "Log",
    };
    // Full names for all tabs or for none, with equal gaps between them.
    let count = sections.len();
    let total = |labels: &[&str]| labels.iter().map(|label| label.width()).sum::<usize>();
    let mut labels: Vec<&str> = sections.iter().map(|section| section.title()).collect();
    if total(&labels) + 2 * count > usize::from(inner.width) {
        labels = sections.iter().map(short).collect();
    }
    let segments = Layout::horizontal(
        labels
            .iter()
            .map(|label| Constraint::Length(label.width() as u16 + 2)),
    )
    .flex(ratatui::layout::Flex::SpaceBetween)
    .split(inner);
    app.ui.tabs = segments
        .iter()
        .copied()
        .zip(sections.iter().copied())
        .collect();

    let active = section_of_app(app);
    for (index, section) in sections.iter().enumerate() {
        let selected = *section == active;
        let available = super::section_available(*section, direct);
        let style = if selected {
            Style::default()
                .fg(theme::SELECTED_FG)
                .bg(theme::SELECTED_BG)
                .add_modifier(Modifier::BOLD)
        } else if available {
            Style::default().fg(theme::TEXT)
        } else {
            Style::default().fg(theme::MUTED)
        };
        let label = labels[index];
        frame.render_widget(
            Paragraph::new(label)
                .style(style)
                .alignment(Alignment::Center),
            segments[index],
        );
    }
}

pub(crate) fn render_footer(frame: &mut ratatui::Frame<'_>, area: Rect, app: &TuiApp) {
    let mut spans = Vec::new();
    let help = help_pairs(app);
    let available_width = area.width.saturating_sub(2) as usize;
    let mut used = 0;
    // Keep meanings visible even when only the most relevant controls fit.
    let help = if help
        .iter()
        .map(|(k, d)| k.width() + d.width() + 3)
        .sum::<usize>()
        > available_width
    {
        let mut compact: Vec<_> = help
            .iter()
            .copied()
            .filter(|(key, _)| matches!(*key, "Enter" | "Esc" | "↑/↓" | "Tab"))
            .collect();
        compact.push(("Ctrl+K", "all keys"));
        compact
    } else {
        help
    };
    for (key, description) in help {
        let width = key.width() + description.width() + 3;
        if used + width > available_width {
            break;
        }
        if used > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            key,
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(":{description}"),
            Style::default().fg(theme::TEXT),
        ));
        used += width;
    }

    let message_line = if let Some(text) = app.message.as_deref() {
        let color = app.message_level.color();
        Line::styled(text, Style::default().fg(color))
    } else if let Some(text) = app.dashboard.error.as_deref() {
        Line::styled(text, Style::default().fg(theme::WARN))
    } else {
        Line::styled("Ready", Style::default().fg(theme::GOOD))
    };

    frame.render_widget(
        Paragraph::new(vec![Line::from(spans), message_line]).block(panel(
            "Ctrl+K help · Ctrl+G message · Ctrl+P/N tabs · Ctrl+C quit",
        )),
        area,
    );
}

pub(crate) fn help_pairs(app: &TuiApp) -> Vec<(&'static str, &'static str)> {
    if let Some(dialog) = super::confirmation::current(app) {
        let action = match app.confirmation.confirmation_focus {
            0 => dialog.action,
            2 => dialog.secondary.unwrap_or("cancel"),
            _ => "cancel",
        };
        if super::confirmation::discard_key(app, &dialog).is_some() {
            return vec![
                ("Esc/D", "discard edits"),
                ("C", "keep editing"),
                ("Enter", action),
            ];
        }
        return vec![("Enter", action), ("Esc", "cancel"), ("PgUp/Dn", "details")];
    }
    if app.screen == Screen::PendingChange {
        if let Some(change) = &app.confirmation.pending {
            if !change.can_rollback() {
                return vec![("Enter/Esc", "back")];
            }
            if !change.can_commit() {
                return vec![
                    ("Tab", "action"),
                    ("Enter", "activate"),
                    ("r", "retry rollback"),
                    ("c", "force cancel"),
                    ("Esc/b", "back"),
                ];
            }
        }
    }
    if app.screen == Screen::RouterPending
        && app
            .router_ui
            .router_pending
            .as_ref()
            .is_some_and(|view| view.commit_indeterminate())
    {
        return vec![("↑/↓", "details"), ("PgUp/Dn", "page"), ("Esc", "back")];
    }
    if app.screen == Screen::Forwarding
        && app
            .router_ui
            .forwarding
            .as_ref()
            .is_some_and(|e| e.editing_source())
    {
        vec![
            ("←/→", "cursor"),
            ("↑/↓", "field"),
            ("Enter", "next"),
            ("Esc", "cancel"),
        ]
    } else if app.screen == Screen::Router && app.router.topology.open {
        vec![("Arrows", "scroll"), ("PgUp/Dn", "page"), ("Esc/t", "back")]
    } else if actions_panel_focused(app)
        && !(app.screen == Screen::Router && app.router.recovery_blocks_mutations())
    {
        vec![
            ("Arrows", "action"),
            ("Enter", "activate"),
            ("Tab/Esc", "list"),
        ]
    } else if app.screen == Screen::Router && app.router.pane == super::router::RouterPane::Sharing
    {
        vec![
            ("a", "add"),
            ("v", "review"),
            ("↑/↓", "connection"),
            ("Tab", "actions"),
            ("Enter", "activate"),
            ("Esc", "back"),
        ]
    } else if app.screen == Screen::Router && app.router.pane == super::router::RouterPane::Ports {
        vec![
            ("a", "add"),
            ("v", "review"),
            ("↑/↓", "rule"),
            ("Tab", "actions"),
            ("Enter", "activate"),
            ("Esc", "back"),
        ]
    } else if app.screen == Screen::Settings
        && app
            .settings_ui
            .settings
            .as_ref()
            .is_some_and(|editor| editor.is_editing())
    {
        vec![
            ("←/→", "cursor"),
            ("Tab/S-Tab", "field"),
            ("Enter/Esc", "finish"),
        ]
    } else if app.screen == Screen::RouterPending
        && app
            .router_ui
            .router_pending
            .as_ref()
            .is_some_and(|view| view.recovery_required())
    {
        vec![
            ("↑/↓", "details"),
            ("PgUp/Dn", "page"),
            ("Enter", "retry rollback"),
            ("c", "force cancel"),
            ("Esc", "back"),
        ]
    } else if app.screen == Screen::Router && app.router.recovery_blocks_mutations() {
        vec![
            ("r", "recovery action"),
            ("1/2/3/4", "route section"),
            ("↑/↓", "move"),
            ("Tab", "actions"),
            ("Enter", "activate"),
            ("Esc", "back"),
        ]
    } else {
        screen_help_pairs(app.screen)
    }
}

/// Keyboard focus is in the actions panel below a list.
fn actions_panel_focused(app: &TuiApp) -> bool {
    match app.screen {
        Screen::Vpn => app.vpn.focus != super::vpn::VpnFocus::List,
        Screen::Log => app.log_view.logs_focus != super::logs::LogFocus::Scroll,
        Screen::Wifi => app.wifi.actions_open,
        Screen::WifiStations => super::wifi_stations::actions_focused(app),
        Screen::Router => match app.router.pane {
            super::router::RouterPane::Sharing | super::router::RouterPane::Ports => {
                app.router.sharing_actions_focused
            }
            _ => app.router.focus == super::router::RouterFocus::Actions,
        },
        _ => false,
    }
}

pub(crate) fn screen_help_pairs(screen: Screen) -> Vec<(&'static str, &'static str)> {
    match screen {
        Screen::PendingTransactions => vec![
            ("↑/↓", "select"),
            ("Enter/click", "actions"),
            ("Esc", "back"),
        ],
        Screen::Dashboard => vec![
            ("p", "pending"),
            ("i", "ports"),
            ("d", "DHCP"),
            ("s", "sharing"),
            ("1/2/Tab", "view"),
            ("PgUp/Dn", "stats scroll"),
            ("↑/↓", "interface"),
            ("←/→", "section"),
            ("Enter", "open"),
            ("Esc", "quit"),
        ],
        Screen::Wifi => vec![
            ("↑/↓", "radio"),
            ("Tab", "actions"),
            ("←/→", "section"),
            ("Enter", "activate"),
            ("Esc", "back"),
        ],
        Screen::WifiConnectPrompt => vec![
            ("↑/↓", "move"),
            ("Enter", "select"),
            ("Ctrl+O", "review"),
            ("type", "edit value"),
            ("Esc", "back"),
        ],
        Screen::WifiEditor | Screen::WifiProfileEditor => vec![
            ("↑/↓", "move"),
            ("Enter", "activate"),
            ("type", "edit value"),
            ("Esc", "back"),
        ],
        Screen::WifiScan => vec![
            ("↑/↓", "network"),
            ("Enter", "create profile"),
            ("Esc", "back"),
        ],
        Screen::WifiProfiles | Screen::WifiApProfiles => {
            vec![("↑/↓", "move"), ("Enter", "select"), ("Esc", "back")]
        }
        Screen::Vpn => vec![
            ("↑/↓", "profile"),
            ("Tab", "actions"),
            ("Enter", "connect/disconnect"),
            ("r", "refresh"),
            ("Esc", "back"),
        ],
        Screen::VpnProfile | Screen::VpnSettings => vec![
            ("Arrows/Tab", "action"),
            ("Enter", "activate"),
            ("r", "refresh"),
            ("Esc", "profiles"),
        ],
        Screen::DhcpInterfaceList => vec![
            ("↑/↓", "move"),
            ("Enter", "edit"),
            ("l", "leases"),
            ("s", "share"),
            ("i", "port"),
            ("←/→", "section"),
            ("Esc", "back"),
        ],
        Screen::InterfaceList => vec![
            ("↑/↓", "move"),
            ("←/→", "section"),
            ("Enter", "select"),
            ("Esc", "back"),
        ],
        Screen::WifiStations => vec![
            ("↑/↓", "client"),
            ("Tab", "actions"),
            ("r", "refresh"),
            ("d", "disconnect"),
            ("Esc", "back"),
        ],
        Screen::DhcpClient => vec![
            ("e/Enter", "edit settings"),
            ("↑/↓", "interface"),
            ("c/r/x/d", "action"),
            ("←/→", "section"),
            ("Esc", "back"),
        ],
        Screen::RouterHealth => vec![
            ("r", "refresh"),
            ("f", "repair"),
            ("↑/↓", "scroll"),
            ("Esc", "back"),
        ],
        Screen::Router => vec![
            ("h", "health / repair"),
            ("u", "uplink / VPN chain"),
            ("1/2/3/4", "route section"),
            ("n", "share via route"),
            ("↑/↓", "move"),
            ("t", "topology"),
            ("Tab", "actions"),
            ("Enter", "activate"),
            ("Del", "delete"),
            ("Esc", "back"),
        ],
        Screen::InterfaceEditor => vec![
            ("↑/↓", "move"),
            ("Enter", "activate"),
            ("Ctrl+S", "review"),
            ("type", "edit value"),
            ("Esc", "back"),
        ],
        Screen::Access
        | Screen::DnsDefaults
        | Screen::DhcpEditor
        | Screen::DhcpClientEditor
        | Screen::RouteEditor
        | Screen::RouterSettings
        | Screen::VpnPolicy => vec![
            ("↑/↓", "move"),
            ("Enter", "activate"),
            ("type", "edit value"),
            ("Esc", "back"),
        ],
        Screen::Settings => vec![
            ("↑/↓", "move"),
            ("←/→", "section"),
            ("Enter", "activate"),
            ("type", "edit value"),
            ("Esc", "back"),
        ],
        Screen::VpnImport => vec![
            ("↑/↓/Tab", "focus"),
            ("Enter/Space", "action"),
            ("Esc", "cancel"),
        ],
        Screen::SettingsPassword => vec![
            ("↑/↓", "field"),
            ("type", "value"),
            ("Enter", "next/submit"),
            ("Esc", "cancel"),
        ],
        Screen::DhcpLeases => vec![
            ("/", "search IP/MAC"),
            ("f", "filter state"),
            ("s", "sort"),
            ("↑/↓", "scroll"),
            ("PgUp/PgDn", "page"),
            ("r/Enter", "refresh"),
            ("Esc", "back"),
        ],
        Screen::Preview | Screen::RouterPlan => vec![
            ("↑/↓", "review"),
            ("PgUp/Dn", "page"),
            ("End", "end"),
            ("Enter", "apply at end"),
            ("Esc", "back"),
        ],
        Screen::Forwarding => vec![
            ("v", "review"),
            ("↑/↓", "field"),
            ("←/→", "choose"),
            ("Enter", "activate"),
            ("Esc", "cancel"),
        ],
        Screen::PortForwarding => vec![
            ("↑/↓", "field"),
            ("←/→", "choose"),
            ("Enter", "next/activate"),
            ("Esc", "cancel"),
        ],
        Screen::PendingChange => vec![
            ("Tab", "choose"),
            ("Enter", "activate"),
            ("r", "roll back"),
            ("Esc", "back"),
        ],
        Screen::RouterPending => vec![
            ("Tab", "choose"),
            ("r", "roll back"),
            ("↑/↓", "details"),
            ("PgUp/Dn", "page"),
            ("Enter", "activate"),
            ("Esc", "back"),
        ],
        Screen::DaemonLogs => vec![
            ("/", "search"),
            ("l", "level"),
            ("r", "refresh"),
            ("e", "export"),
            ("End", "follow"),
            ("Esc", "session"),
        ],
        Screen::Log => vec![
            ("2", "daemon logs"),
            ("↑/↓", "scroll"),
            ("Tab", "actions"),
            ("PgUp/PgDn", "page"),
            ("←/→", "section"),
            ("Enter", "activate"),
            ("Esc", "back"),
        ],
    }
}

#[cfg(test)]
mod tests;

pub(crate) struct ChangeReviewState<'a> {
    pub(crate) offline: bool,
    pub(crate) cancel_selected: bool,
    pub(crate) scroll: &'a mut usize,
    pub(crate) max_scroll: &'a mut usize,
}

/// Actions of an applied change that waits for its confirmation.
pub(crate) fn render_confirmation_actions(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    ui: &mut UiLayout,
    focus: usize,
) {
    let bar = ActionBar::new(area.width, ["Confirm changes", "Roll back now"]).inline();
    let [controls, _, hint] = Layout::vertical([
        Constraint::Length(bar.height()),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    bar.render(frame, controls, ui, Some(focus), &[1]);
    frame.render_widget(
        Paragraph::new("Check the connection first. Esc leaves the timer running.")
            .style(Style::default().fg(theme::MUTED)),
        hint,
    );
}

/// Shared review presentation. Enter applies only after opening this separate step.
pub(crate) fn render_change_review(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    ui: &mut UiLayout,
    title: &str,
    mut lines: Vec<String>,
    state: ChangeReviewState<'_>,
) {
    let ChangeReviewState {
        offline,
        cancel_selected,
        scroll,
        max_scroll,
    } = state;
    lines.push(if offline {
        "Saved immediately; applies on device return. No automatic rollback."
    } else {
        "Network unchanged. Apply temporarily, then confirm connectivity. Without confirmation, rollback is scheduled."
    }.into());
    let last = lines.len() - 1;
    let lines = lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            if index == last {
                Line::styled(line, Style::default().fg(theme::WARN))
            } else {
                Line::from(line)
            }
        })
        .collect();
    let apply = if offline {
        "Save for device return"
    } else {
        "Apply temporarily"
    };
    render_review(
        frame,
        area,
        ui,
        title,
        lines,
        apply,
        |_, _| Some(usize::from(cancel_selected)),
        (scroll, max_scroll),
    );
}

/// Plan above, actions pinned below. `selected` picks the focused action from
/// the scroll offset and its maximum.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_review(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    ui: &mut UiLayout,
    title: &str,
    lines: Vec<Line<'static>>,
    apply: &str,
    selected: impl FnOnce(usize, usize) -> Option<usize>,
    (scroll, max_scroll): (&mut usize, &mut usize),
) {
    let block = panel(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let bar = ActionBar::new(inner.width, [apply, "Back to editing"]);
    let [body, hint, controls] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(bar.height()),
    ])
    .areas(inner);
    let lines = wrap_lines(lines, body.width);
    *max_scroll = lines.len().saturating_sub(usize::from(body.height.max(1)));
    *scroll = (*scroll).min(*max_scroll);
    frame.render_widget(
        Paragraph::new(lines).scroll(((*scroll).min(u16::MAX as usize) as u16, 0)),
        body,
    );
    frame.render_widget(Paragraph::new(scroll_hint(*scroll, *max_scroll)), hint);
    let selected = selected(*scroll, *max_scroll);
    bar.render(frame, controls, ui, selected, &[]);
}

/// The plans of interface and router changes. Apply is focused only at the end,
/// because Enter is refused before the whole plan was shown.
pub(crate) fn render_plan_review(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    ui: &mut UiLayout,
    title: &str,
    lines: Vec<Line<'static>>,
    apply: &str,
    scroll: (&mut usize, &mut usize),
) {
    render_review(
        frame,
        area,
        ui,
        title,
        lines,
        apply,
        |offset, max| (offset >= max).then_some(0),
        scroll,
    );
}

pub(crate) fn wrap_lines(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .flat_map(|line| {
            let style = line.style;
            super::logs::wrap_log_message(&line.to_string(), width as usize)
                .into_iter()
                .map(move |text| Line::styled(text, style))
        })
        .collect()
}

/// Wrap explanatory text but keep fields intact: their caret and focus marker
/// depend on the original spans.
pub(crate) fn wrap_notes(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
    if line.spans.len() == 1 && line.width() > usize::from(width) {
        // Keep the indent of a note on its continuation lines.
        let text = line.to_string();
        let body = text.trim_start();
        let indent = " ".repeat(text.len() - body.len());
        let rest = width.saturating_sub(indent.len() as u16).max(1);
        wrap_lines(vec![Line::styled(body.to_owned(), line.style)], rest)
            .into_iter()
            .map(|part| Line::styled(format!("{indent}{part}"), part.style))
            .collect()
    } else {
        vec![line]
    }
}

pub(crate) fn scroll_change_review(
    key: crossterm::event::KeyCode,
    scroll: &mut usize,
    max_scroll: usize,
) -> bool {
    use crossterm::event::KeyCode;
    *scroll = match key {
        KeyCode::PageUp => scroll.saturating_sub(5),
        KeyCode::PageDown => scroll.saturating_add(5).min(max_scroll),
        KeyCode::Home => 0,
        KeyCode::End => max_scroll,
        _ => return false,
    };
    true
}

/// Wrap editable rows without losing the cursor or per-field validation styles.
pub(crate) fn wrap_styled_lines(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = usize::from(width.max(1));
    let mut output = Vec::new();
    for line in lines {
        let mut row = Line::default().style(line.style);
        let mut used = 0;
        for span in line.spans {
            for grapheme in span.content.graphemes(true) {
                let cells = UnicodeWidthStr::width(grapheme);
                if used > 0 && used + cells > width {
                    output.push(row);
                    row = Line::default().style(line.style);
                    used = 0;
                }
                row.spans
                    .push(Span::styled(grapheme.to_owned(), span.style));
                used += cells;
            }
        }
        output.push(row);
    }
    output
}
