//! Internet sharing is independent of the route list. Editing only stages intent.
use std::collections::HashSet;

use super::{
    layout::{panel, wrap_styled_lines as wrap_lines},
    logs::LogLevel,
    router::{RouterData, RouterPane},
    theme, Screen, TuiApp,
};
use crate::tui::api::client::ApiClient;
use crossterm::event::KeyCode;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Cell, Paragraph, Row, Table},
};
use traffic_masq_protocol::{
    validate_forwarding, ForwardingConfigView as ForwardingConfig, InterfaceRole,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    From,
    To,
    Masquerade,
    Advanced,
    Source,
    Save,
    Review,
}

#[derive(Debug, Clone)]
pub(crate) struct ForwardingEditor {
    return_screen: Screen,
    rules: Vec<ForwardingConfig>,
    editing: Option<usize>,
    interfaces: Vec<String>,
    from: usize,
    to: usize,
    masquerade: bool,
    advanced: bool,
    source: String,
    cursor: usize,
    field: Field,
    error: Option<String>,
    error_field: Option<Field>,
}

impl ForwardingEditor {
    pub(super) fn editing_source(&self) -> bool {
        self.field == Field::Source
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = vec![Field::From, Field::To, Field::Masquerade, Field::Advanced];
        if self.advanced {
            fields.push(Field::Source);
        }
        fields.extend([Field::Save, Field::Review]);
        fields
    }

    fn save(&self) -> Result<Vec<ForwardingConfig>, super::input::FormError<Field>> {
        use super::input::FormError;
        let source_subnet = if self.source.trim().is_empty() {
            None
        } else {
            Some(self.source.trim().parse::<ipnet::Ipv4Net>().map_err(|_| {
                FormError::field(
                    Field::Source,
                    "Enter an IPv4 subnet, e.g. 192.168.10.0/24, or leave it empty",
                )
            })?)
        };
        if self.from == self.to {
            return Err(FormError::field(
                Field::To,
                "Choose a different egress interface",
            ));
        }
        if source_subnet.is_some_and(|net| net != net.trunc()) {
            return Err(FormError::field(
                Field::Source,
                "Source subnet must have no host bits",
            ));
        }
        let rule = ForwardingConfig {
            from: self.interfaces[self.from].clone(),
            to: self.interfaces[self.to].clone(),
            masquerade: self.masquerade,
            source_subnet,
        };
        let mut rules = self.rules.clone();
        if let Some(index) = self.editing {
            rules[index] = rule;
        } else {
            rules.push(rule);
        }
        validate_forwarding(&rules).map_err(FormError::form)?;
        Ok(rules)
    }
}

/// None means saved configuration has not been loaded.
pub(crate) fn displayed_rules(router: &RouterData) -> Option<Vec<ForwardingConfig>> {
    if !router.topology.loaded && router.proposed_router_config.forwarding.is_none() {
        return None;
    }
    Some(
        router
            .proposed_router_config
            .forwarding
            .clone()
            .unwrap_or_default(),
    )
}

async fn load_rules(app: &mut TuiApp, client: &ApiClient) -> Option<Vec<ForwardingConfig>> {
    if !app.router.staged {
        super::router::load_router_data(app, client).await;
        if !app.router.topology.loaded {
            app.push_message(
                LogLevel::Error,
                "Could not refresh saved sharing configuration; refresh and try again",
            );
            return None;
        }
    }
    let rules = displayed_rules(&app.router);
    if rules.is_none() {
        app.push_message(
            LogLevel::Error,
            "Could not load saved sharing configuration; refresh and try again",
        );
    }
    rules
}

pub(crate) async fn open_from_route(app: &mut TuiApp, client: &ApiClient) {
    let Some(interface) = app
        .router
        .route_rows()
        .get(app.router.selected_route)
        .and_then(super::router::row_config)
        .and_then(|route| route.output_interface)
    else {
        app.push_message(
            LogLevel::Warn,
            "Select a route with an output interface first",
        );
        return;
    };
    open(app, client, false, Some(interface)).await;
}

async fn open(app: &mut TuiApp, client: &ApiClient, edit: bool, egress: Option<String>) {
    let selected = displayed_rules(&app.router)
        .and_then(|rules| rules.get(app.router.selected_connection).cloned());
    let Some(rules) = load_rules(app, client).await else {
        return;
    };
    let editing = if edit {
        let Some(index) = selected
            .as_ref()
            .and_then(|selected| rules.iter().position(|rule| rule == selected))
        else {
            app.push_message(
                LogLevel::Warn,
                "The selected connection changed; refresh and select it again",
            );
            return;
        };
        Some(index)
    } else {
        None
    };
    start_editor(app, rules, editing, egress, None);
}

pub(super) async fn open_from_dhcp(app: &mut TuiApp, client: &ApiClient) {
    let Some(name) = super::interfaces::selected_interface_name(app) else {
        app.push_message(LogLevel::Warn, "Select a LAN port first.");
        return;
    };
    let Some(rules) = load_rules(app, client).await else {
        return;
    };
    if let Some(index) = rules.iter().position(|rule| rule.from == name) {
        super::router::select_pane(app, RouterPane::Sharing);
        app.router.selected_connection = index;
        app.screen = Screen::Router;
        app.push_message(
            LogLevel::Info,
            format!("Found a sharing rule for {name}. Press Enter to edit it."),
        );
        return;
    }
    if app.router.recovery_blocks_mutations() || app.router_ui.router_pending.is_some() {
        app.push_message(
            LogLevel::Warn,
            "Resolve pending router changes in Route before adding sharing.",
        );
        return;
    }
    let managed_output = app
        .router
        .saved_interfaces
        .iter()
        .find(|port| port.name == name)
        .and_then(|port| port.configured.as_ref())
        .is_some_and(|config| config.managed && config.role == InterfaceRole::Output);
    if !managed_output {
        app.push_message(
            LogLevel::Warn,
            "Sharing needs a managed Output. Press i to edit this port.",
        );
        return;
    }
    start_editor(app, rules, None, None, Some(name));
}

fn start_editor(
    app: &mut TuiApp,
    rules: Vec<ForwardingConfig>,
    editing: Option<usize>,
    egress: Option<String>,
    lan: Option<String>,
) {
    let mut interfaces = super::router::sharing_interface_names(app);
    if let Some(egress) = &egress {
        interfaces.push(egress.clone());
    }
    interfaces.sort();
    interfaces.dedup();
    if interfaces.len() < 2 {
        app.push_message(
            LogLevel::Warn,
            "Sharing needs two interfaces. Create/connect interfaces or VPN tunnels first.",
        );
        return;
    }
    let rule = editing.map(|index| &rules[index]);
    let (default_from, default_to) = if let Some(name) = lan.as_ref() {
        let Some(from) = interfaces.iter().position(|candidate| candidate == name) else {
            return;
        };
        let Some(to) =
            default_egress(app, &interfaces).filter(|to| *to != from && interfaces[*to] != "lo")
        else {
            app.push_message(
                LogLevel::Warn,
                "No separate default uplink. Choose an exit in Route → Internet sharing.",
            );
            return;
        };
        (from, to)
    } else {
        preferred_new_connection_endpoints(app, &interfaces, egress.as_deref(), &rules)
    };
    let to = rule
        .and_then(|rule| interfaces.iter().position(|name| name == &rule.to))
        .unwrap_or(default_to);
    let from = rule
        .and_then(|rule| interfaces.iter().position(|name| name == &rule.from))
        .unwrap_or(default_from);
    let source = rule
        .and_then(|rule| rule.source_subnet)
        .map_or(String::new(), |subnet| subnet.to_string());
    let editor = ForwardingEditor {
        return_screen: if lan.is_some() {
            Screen::DhcpInterfaceList
        } else {
            Screen::Router
        },
        interfaces,
        editing,
        from,
        to,
        masquerade: rule.is_none_or(|rule| rule.masquerade),
        advanced: !source.is_empty(),
        cursor: super::input::grapheme_count(&source),
        source,
        rules,
        field: Field::From,
        error: None,
        error_field: None,
    };
    app.router_ui.forwarding = Some(editor);
    app.screen = Screen::Forwarding;
}

pub(super) fn default_egress(app: &TuiApp, interfaces: &[String]) -> Option<usize> {
    app.dashboard
        .routes
        .as_ref()
        .and_then(|routes| {
            routes
                .iter()
                .filter(|route| route.destination.prefix_len() == 0)
                .filter_map(|route| {
                    let name = route.output_interface.as_ref()?;
                    let index = interfaces.iter().position(|candidate| candidate == name)?;
                    Some((route.table != 254, route.metric.unwrap_or(0), index))
                })
                .min()
                .map(|(_, _, index)| index)
        })
        .or_else(|| {
            app.dashboard.interfaces.iter().find_map(|status| {
                status.has_default_route.then(|| {
                    interfaces
                        .iter()
                        .position(|name| name == &status.interface.name)
                })?
            })
        })
}

fn preferred_new_connection_endpoints(
    app: &TuiApp,
    interfaces: &[String],
    explicit_egress: Option<&str>,
    rules: &[ForwardingConfig],
) -> (usize, usize) {
    let fallback_to = usize::from(interfaces.len() > 1);
    let to = explicit_egress
        .and_then(|egress| interfaces.iter().position(|name| name == egress))
        .or_else(|| default_egress(app, interfaces))
        .unwrap_or(fallback_to);

    let outputs = || {
        interfaces.iter().enumerate().filter(|(index, name)| {
            *index != to
                && app.dashboard.managed.get(*name).copied().unwrap_or(false)
                && app.dashboard.roles.get(*name) == Some(&InterfaceRole::Output)
        })
    };
    // Offer a LAN without sharing first instead of repeating an existing rule.
    let from = outputs()
        .find(|(_, name)| !rules.iter().any(|rule| &rule.from == *name))
        .or_else(|| outputs().next())
        .map(|(index, _)| index)
        .or_else(|| {
            app.dashboard.interfaces.iter().find_map(|status| {
                if status.has_default_route {
                    return None;
                }
                interfaces
                    .iter()
                    .position(|name| name == &status.interface.name)
                    .filter(|index| *index != to)
            })
        })
        .unwrap_or_else(|| usize::from(to == 0));

    (from, to)
}

fn stage(app: &mut TuiApp, rules: Vec<ForwardingConfig>) {
    app.router.selected_connection = app
        .router
        .selected_connection
        .min(rules.len().saturating_sub(1));
    app.router.proposed_router_config.forwarding = Some(rules);
    app.router.staged = true;
    app.push_message(
        LogLevel::Info,
        "Router draft updated — not applied. Review / Apply to continue.",
    );
    app.router.error = None;
}

const ACTIONS: [&str; 7] = [
    "[Add]",
    "[Edit]",
    "[Delete]",
    "[Review / Apply]",
    "[Refresh]",
    "[Diagnose]",
    "[Saved devices]",
];

fn sharing_notices(app: &TuiApp) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if app.router.staged {
        lines.push(Line::styled(
            "Draft — not applied. Press v to review all router changes.",
            Style::default().fg(theme::WARN),
        ));
    }
    let mut missing: Vec<_> = app
        .dashboard
        .inventory
        .as_deref()
        .unwrap_or(&app.router.saved_interfaces)
        .iter()
        .filter(|entry| {
            entry.configured.is_some()
                && entry.presence == traffic_masq_protocol::InterfacePresence::Missing
                && !entry.observation_stale
        })
        .map(|entry| entry.name.as_str())
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if !missing.is_empty() {
        lines.push(Line::styled(
            format!(
                "Saved, not connected: {}. Saved devices (i): edit or delete settings.",
                missing.join(", ")
            ),
            Style::default().fg(theme::WARN),
        ));
    }
    for (label, reason) in [
        ("Router interfaces", &app.router.health.interfaces),
        ("Router routes", &app.router.health.routes),
        ("Router DHCP", &app.router.health.dhcp),
        ("Router firewall / NAT", &app.router.health.dataplane),
    ] {
        if let Some(reason) = reason {
            lines.push(Line::styled(
                format!("{label}: {reason}"),
                Style::default().fg(theme::WARN),
            ));
        }
    }
    if let Some(reason) = &app.router.health.uplink_dhcp {
        lines.push(Line::styled(
            format!("Upstream DHCP: {reason}"),
            Style::default().fg(theme::WARN),
        ));
    }
    lines.push(Line::styled(
        "d: Diagnose (router ICMP probe). Device presence does not verify Internet.",
        Style::default().fg(theme::MUTED),
    ));
    lines
}

pub(crate) fn render_list(frame: &mut ratatui::Frame<'_>, area: Rect, app: &mut TuiApp) {
    let mut notices = wrap_lines(sharing_notices(app), area.width);
    let max_lines = usize::from(area.height.saturating_sub(10).clamp(1, 8));
    if notices.len() > max_lines {
        notices.truncate(max_lines);
        notices[max_lines - 1] = Line::styled(
            "More router details: Diagnose (d)",
            Style::default().fg(theme::WARN),
        );
    }
    let chunks = Layout::vertical([
        Constraint::Length(notices.len() as u16),
        Constraint::Min(3),
        Constraint::Length(4),
    ])
    .split(area);
    frame.render_widget(Paragraph::new(notices), chunks[0]);
    let block = panel("Internet sharing");
    let inner = block.inner(chunks[1]);
    let rules = displayed_rules(&app.router);
    let rules_slice = rules.as_deref().unwrap_or(&[]);
    app.router.selected_connection = app
        .router
        .selected_connection
        .min(rules_slice.len().saturating_sub(1));
    let row_height = if rules_slice.iter().any(|rule| {
        super::interface_status::relationship(app, &rule.from).is_some()
            || super::interface_status::relationship(app, &rule.to).is_some()
    }) {
        4
    } else {
        3
    };
    let visible = usize::from(inner.height.saturating_sub(1) / row_height);
    let scroll = app
        .router
        .selected_connection
        .saturating_sub(visible.saturating_sub(1));
    let observed: Option<HashSet<&str>> = app.dashboard.interfaces_updated.map(|_| {
        app.dashboard
            .interfaces
            .iter()
            .map(|status| status.interface.name.as_str())
            .collect()
    });
    let rows = rules_slice
        .iter()
        .enumerate()
        .skip(scroll)
        .take(visible)
        .map(|(index, rule)| {
            let inventory_unknown = [&rule.from, &rule.to].iter().any(|name| {
                app.router.saved_interfaces.iter().any(|entry| {
                    entry.name == **name
                        && entry.presence == traffic_masq_protocol::InterfacePresence::Unknown
                })
            });
            let (from_missing, to_missing) = observed.as_ref().map_or((false, false), |names| {
                (
                    !names.contains(rule.from.as_str()),
                    !names.contains(rule.to.as_str()),
                )
            });
            let status = if observed.is_none() || inventory_unknown {
                "Unknown"
            } else {
                match (from_missing, to_missing) {
                    (true, true) => "Both missing",
                    (true, false) => "From missing",
                    (false, true) => "Through missing",
                    (false, false) => "Present",
                }
            };
            let interface_style = |missing| {
                if missing {
                    Style::default().fg(theme::WARN)
                } else {
                    Style::default()
                }
            };
            Row::new(vec![
                Cell::from(if index == app.router.selected_connection {
                    "▶"
                } else {
                    " "
                }),
                Cell::from(super::interface_status::cell(app, &rule.from))
                    .style(interface_style(from_missing)),
                Cell::from(super::interface_status::cell(app, &rule.to))
                    .style(interface_style(to_missing)),
                Cell::from(if rule.masquerade { "on" } else { "off" }),
                Cell::from(
                    rule.source_subnet
                        .map_or("any".into(), |subnet| subnet.to_string()),
                ),
                Cell::from(status).style(interface_style(from_missing || to_missing)),
            ])
            .height(row_height)
            .style(
                if index == app.router.selected_connection && !app.router.sharing_actions_focused {
                    super::layout::selected_row()
                } else {
                    Style::default()
                },
            )
        });
    let table = Table::new(
        rows,
        [
            Constraint::Length(1),
            Constraint::Min(15),
            Constraint::Min(15),
            Constraint::Length(4),
            Constraint::Length(18),
            Constraint::Length(15),
        ],
    )
    .header(
        Row::new(["", "From", "Through", "NAT", "Source subnet", "Interfaces"])
            .style(Style::default().fg(theme::MUTED)),
    )
    .block(block);
    frame.render_widget(table, chunks[1]);
    app.ui.list_area = Some(Rect::new(
        inner.x,
        inner.y.saturating_add(1),
        inner.width,
        inner.height.saturating_sub(1),
    ));
    app.ui.list_row_height = row_height;
    app.ui.list_count = rules_slice.len();
    app.ui.list_scroll_offset = scroll;
    if rules_slice.is_empty() {
        frame.render_widget(
            Paragraph::new(if rules.is_some() {
                "No connections. Press Enter to share Internet between two interfaces."
            } else {
                "Unavailable data — refresh before editing"
            }),
            app.ui.list_area.unwrap(),
        );
    }
    let block = panel("Actions");
    let inner = block.inner(chunks[2]);
    frame.render_widget(block, chunks[2]);
    let selected = app
        .router
        .sharing_actions_focused
        .then_some(app.router.sharing_action);
    super::layout::ActionBar::new(inner.width, ACTIONS).render(
        frame,
        inner,
        &mut app.ui,
        selected,
        &[2],
    );
}

pub(crate) async fn handle_list_key(app: &mut TuiApp, key: KeyCode, client: &ApiClient) {
    let rules = displayed_rules(&app.router);
    let len = rules.as_ref().map_or(0, Vec::len);
    match key {
        KeyCode::Esc => {
            if app.router.sharing_actions_focused {
                app.router.sharing_actions_focused = false;
            } else {
                super::router::select_pane(app, RouterPane::Routes);
            }
        }
        KeyCode::Tab | KeyCode::BackTab => {
            app.router.sharing_actions_focused = !app.router.sharing_actions_focused
        }
        KeyCode::Char('v') => super::router::open_router_plan(app, client).await,
        KeyCode::Char('a') => open(app, client, false, None).await,
        KeyCode::Char('d') => diagnose(app, client).await,
        KeyCode::Char('i') => open_saved_device(app, client).await,
        KeyCode::Delete => delete(app, client).await,
        KeyCode::Up if !app.router.sharing_actions_focused => {
            app.router.selected_connection = app.router.selected_connection.saturating_sub(1)
        }
        KeyCode::Down
            if !app.router.sharing_actions_focused && app.router.selected_connection + 1 < len =>
        {
            app.router.selected_connection += 1;
        }
        KeyCode::Left | KeyCode::Up if app.router.sharing_actions_focused => {
            app.router.sharing_action = app.router.sharing_action.saturating_sub(1)
        }
        KeyCode::Right | KeyCode::Down if app.router.sharing_actions_focused => {
            app.router.sharing_action = (app.router.sharing_action + 1).min(ACTIONS.len() - 1)
        }
        KeyCode::Enter | KeyCode::Char(' ') => {
            if !app.router.sharing_actions_focused {
                if rules.is_some() {
                    open(app, client, len > 0, None).await;
                }
                return;
            }
            match app.router.sharing_action {
                0 => open(app, client, false, None).await,
                1 => {
                    if len > 0 {
                        open(app, client, true, None).await;
                    }
                }
                2 => delete(app, client).await,
                3 => super::router::open_router_plan(app, client).await,
                5 => diagnose(app, client).await,
                6 => open_saved_device(app, client).await,
                _ => super::router::refresh_router_data(app, client).await,
            }
        }
        _ => {}
    }
}

async fn open_saved_device(app: &mut TuiApp, client: &ApiClient) {
    // Use the same inventory and editor as Interfaces, including revision checks
    // and the offline edit/delete confirmation flow.
    let entries = app
        .dashboard
        .inventory
        .as_deref()
        .unwrap_or(&app.router.saved_interfaces);
    let selected = entries.iter().position(|entry| {
        entry.configured.is_some()
            && entry.presence == traffic_masq_protocol::InterfacePresence::Missing
            && !entry.observation_stale
    });
    let Some(index) = selected else {
        app.screen = Screen::InterfaceList;
        return;
    };
    if app.dashboard.inventory.is_none() {
        app.dashboard.inventory = Some(app.router.saved_interfaces.clone());
        app.dashboard.intent_revision = app.router.editor_revision;
    }
    super::interfaces::set_interface_selection(app, index);
    app.screen = Screen::InterfaceList;
    super::interfaces::open_editor(app, client).await;
}

async fn diagnose(app: &mut TuiApp, client: &ApiClient) {
    let selected = displayed_rules(&app.router)
        .and_then(|rules| rules.get(app.router.selected_connection).cloned());
    let Some(rule) = selected else {
        app.show_message(
            LogLevel::Warn,
            "Select an Internet sharing connection to diagnose",
        );
        return;
    };
    let response = client
        .request(&traffic_masq_protocol::ControlRequest::SharingDiagnostics {
            from: rule.from,
            to: rule.to,
        })
        .await;
    let text = match response {
        Ok(traffic_masq_protocol::ControlResponse::SharingDiagnostics { report }) => {
            let mut text = format!(
                "Internet sharing diagnostics: {} -> {}\nSnapshot (Unix seconds): {}\n",
                report.from, report.to, report.captured_at_unix
            );
            for section in report.sections {
                text.push_str(&format!("\n{}\n{}\n", section.title, section.detail));
            }
            text
        }
        Ok(traffic_masq_protocol::ControlResponse::Error { message }) => {
            format!("Sharing diagnostics unavailable: {message}")
        }
        Ok(_) => "Sharing diagnostics unavailable: unexpected daemon response".into(),
        Err(error) => format!("Sharing diagnostics unavailable: {error}"),
    };
    app.show_message(LogLevel::Info, text);
    app.message_open = true;
    app.message_scroll = 0;
}

async fn delete(app: &mut TuiApp, client: &ApiClient) {
    let selected = displayed_rules(&app.router)
        .and_then(|rules| rules.get(app.router.selected_connection).cloned());
    let Some(selected) = selected else {
        return;
    };
    let Some(mut rules) = load_rules(app, client).await else {
        return;
    };
    if let Some(index) = rules.iter().position(|rule| rule == &selected) {
        rules.remove(index);
        stage(app, rules);
    } else {
        app.push_message(
            LogLevel::Warn,
            "The selected connection changed; refresh and select it again",
        );
    }
}

pub(crate) fn render(frame: &mut ratatui::Frame<'_>, area: Rect, app: &mut TuiApp) {
    let Some(editor) = &app.router_ui.forwarding else {
        return;
    };
    let block = panel(if editor.editing.is_some() {
        "Route · Edit sharing"
    } else {
        "Route · Add sharing"
    });
    let review_label = if editor.field == Field::Source {
        "Review all changes"
    } else {
        "Review all changes (v)"
    };
    let bar =
        super::layout::ActionBar::new(block.inner(area).width, ["Save to draft", review_label]);
    let [inner, controls] = bar.split(block.inner(area));
    frame.render_widget(block, area);

    let mut lines = wrap_lines(
        vec![
            Line::styled(
                format!(
                    "{} → {}   NAT {}   Source: {}",
                    editor.interfaces[editor.from],
                    editor.interfaces[editor.to],
                    if editor.masquerade { "on" } else { "off" },
                    if editor.source.trim().is_empty() {
                        "any"
                    } else {
                        editor.source.trim()
                    }
                ),
                Style::default().fg(theme::ACCENT),
            ),
            Line::styled(
                "Review includes this connection and other draft edits. No changes applied.",
                Style::default().fg(theme::MUTED),
            ),
            Line::from(""),
        ],
        inner.width,
    );
    let mut focus_row = 0;

    for field in editor.fields() {
        let selected = editor.field == field;
        let style = if editor.error_field == Some(field) {
            Style::default().fg(theme::BAD)
        } else if selected {
            super::layout::selected_row()
        } else {
            Style::default()
        };
        let label = match field {
            Field::From => format!(
                "Traffic from: {}",
                super::interface_status::describe(app, &editor.interfaces[editor.from])
            ),
            Field::To => format!(
                "Internet through: {}",
                super::interface_status::describe(app, &editor.interfaces[editor.to])
            ),
            Field::Masquerade => format!(
                "Masquerade: {}",
                if editor.masquerade { "on" } else { "off" }
            ),
            Field::Advanced => format!("Advanced {}", if editor.advanced { "▾" } else { "▸" }),
            Field::Source => format!(
                "Source subnet: {}",
                if editor.source.is_empty() {
                    "any"
                } else {
                    &editor.source
                }
            ),
            Field::Save | Field::Review => continue,
        };
        if selected {
            focus_row = lines.len();
        }
        let mut row = Vec::new();
        if field == Field::Source && selected {
            let mut spans = vec![Span::styled("▶ Source subnet: ", style)];
            spans.extend(super::input::render_value_with_cursor(
                &editor.source,
                editor.cursor,
                true,
                style,
            ));
            row.push(Line::from(spans));
        } else {
            row.push(Line::styled(
                format!("{}{}", if selected { "▶ " } else { "  " }, label),
                style,
            ));
        }
        let row = wrap_lines(row, inner.width);
        lines.extend(if selected {
            super::layout::focus_rows(row, inner.width)
        } else {
            row
        });
        if editor.error_field == Some(field) {
            if let Some(error) = &editor.error {
                lines.extend(wrap_lines(
                    vec![Line::styled(
                        format!("  Error: {error}"),
                        Style::default().fg(theme::BAD),
                    )],
                    inner.width,
                ));
            }
        }
    }
    if editor.error_field.is_none() {
        if let Some(error) = &editor.error {
            lines.extend(wrap_lines(
                vec![Line::styled(
                    format!("Rule conflict: {error}"),
                    Style::default().fg(theme::BAD),
                )],
                inner.width,
            ));
        }
    }
    let offset = if editor.error.is_some() && editor.error_field.is_none() {
        lines.len().saturating_sub(inner.height as usize)
    } else if editor.error_field == Some(editor.field) {
        focus_row
    } else {
        focus_row.saturating_sub(inner.height.saturating_sub(3) as usize)
    };
    frame.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), inner);
    bar.render(
        frame,
        controls,
        &mut app.ui,
        match editor.field {
            Field::Save => Some(0),
            Field::Review => Some(1),
            _ => None,
        },
        &[],
    );
}

pub(crate) fn focus_action(app: &mut TuiApp, slot: usize) {
    if let Some(editor) = &mut app.router_ui.forwarding {
        editor.field = if slot == 1 {
            Field::Review
        } else {
            Field::Save
        };
    }
}

pub(crate) async fn handle_key(app: &mut TuiApp, key: KeyCode, client: &ApiClient) {
    let Some(editor) = &mut app.router_ui.forwarding else {
        app.screen = Screen::Router;
        return;
    };
    let review = (key == KeyCode::Char('v') && editor.field != Field::Source)
        || (key == KeyCode::Enter && editor.field == Field::Review);
    match key {
        KeyCode::Esc => {
            app.screen = editor.return_screen;
            app.router_ui.forwarding = None;
        }
        KeyCode::Up | KeyCode::BackTab | KeyCode::Down | KeyCode::Tab => {
            let fields = editor.fields();
            let forward = !matches!(key, KeyCode::Up | KeyCode::BackTab);
            editor.field = super::input::move_clamped(&fields, editor.field, forward);
        }
        _ if review || (key == KeyCode::Enter && editor.field == Field::Save) => {
            match editor.save() {
                Ok(rules) => {
                    let selected = editor.editing.unwrap_or(rules.len() - 1);
                    stage(app, rules);
                    app.router.selected_connection = selected;
                    app.router_ui.forwarding = None;
                    app.screen = Screen::Router;
                    super::router::select_pane(app, RouterPane::Sharing);
                    if review {
                        super::router::open_router_plan(app, client).await;
                    }
                }
                Err(error) => {
                    editor.error_field = error.field;
                    if let Some(field) = error.field {
                        editor.field = field;
                        if field == Field::Source {
                            editor.advanced = true;
                        }
                    }
                    editor.error = Some(error.message);
                }
            }
        }
        KeyCode::Enter if editor.field == Field::Source => editor.field = Field::Save,
        key if editor.field == Field::Source => {
            let handled = super::input::TextEditor::new(&mut editor.source, &mut editor.cursor)
                .handle_key(key);
            if handled {
                editor.error = None;
                editor.error_field = None;
            }
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => {
            editor.error = None;
            editor.error_field = None;
            let delta = if key == KeyCode::Left {
                editor.interfaces.len() - 1
            } else {
                1
            };
            match editor.field {
                Field::From => editor.from = (editor.from + delta) % editor.interfaces.len(),
                Field::To => editor.to = (editor.to + delta) % editor.interfaces.len(),
                Field::Masquerade => editor.masquerade = !editor.masquerade,
                Field::Advanced => editor.advanced = !editor.advanced,
                _ => {}
            }
        }
        _ => {}
    }
}

pub(super) async fn quick_sharing(
    app: &mut TuiApp,
    client: &ApiClient,
    radio: String,
    input: String,
) {
    if app.router.staged || super::wifi::quick::uplink(app, Some(&input)).is_none() {
        app.push_message(
            LogLevel::Warn,
            "Wi-Fi saved. Verify the uplink and existing draft in Route → Internet sharing.",
        );
        return;
    }
    app.screen = Screen::Router;
    super::router::select_pane(app, RouterPane::Sharing);
    app.router.coordinator_status = None;
    let Some(mut rules) = load_rules(app, client).await else {
        return;
    };
    if app.router.coordinator_status != Some(traffic_masq_protocol::CoordinatorStatus::Idle)
        || app.router.recovery_blocks_mutations()
        || app.router.error.is_some()
        || app.router_ui.router_pending.is_some()
        || rules.iter().any(|rule| rule.from == radio)
    {
        app.push_message(
            LogLevel::Warn,
            "Wi-Fi saved. Check router status and existing sharing rules before continuing.",
        );
        return;
    }
    rules.push(ForwardingConfig {
        from: radio,
        to: input,
        masquerade: true,
        source_subnet: None,
    });
    if let Err(reason) = validate_forwarding(&rules) {
        app.push_message(
            LogLevel::Warn,
            format!("Wi-Fi saved. Check sharing: {reason}"),
        );
        return;
    }
    stage(app, rules);
    app.push_message(
        LogLevel::Info,
        "2/2 · Wi-Fi saved. Review Internet sharing, apply, test a client, then Commit.",
    );
    super::router::open_router_plan(app, client).await;
}

#[cfg(test)]
mod tests;
