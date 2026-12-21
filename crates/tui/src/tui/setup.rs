//! Task guide. Only existing editors may submit network changes.
use super::*;
use ratatui::layout::Rect;
use ratatui::widgets::Wrap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Ethernet,
    Wireless,
    AccessPoint,
    Lan,
    Pool,
    Share,
    Profile,
    Chain,
    Check,
}

impl Step {
    fn detail(self) -> (&'static str, &'static str, Section) {
        match self {
            Self::Ethernet => ("Check the wired uplink", "Find the interface with Internet access. An external manager can keep the uplink. Do not release your SSH connection.", Section::Interfaces),
            Self::Wireless => ("Check the Wi-Fi uplink", "Use the connected radio as input. If already online, leave its owner in place. Otherwise check Wi-Fi client support before connecting.", Section::Wifi),
            Self::AccessPoint => ("Create a Wi-Fi access point", "Enter for quick setup. Choose a name, password and country. We suggest a subnet, set up DHCP and prepare sharing after you confirm.", Section::Wifi),
            Self::Lan => ("Set the client-facing address", "Choose the output interface. Release it from its previous owner first. Use a separate subnet such as 192.168.50.1/24 if free. Review and commit.", Section::Interfaces),
            Self::Pool => ("Give clients addresses with DHCP", "Select the output port. Use a pool in its subnet, the router address and working DNS. Avoid existing DHCP servers. Review and commit.", Section::Dhcp),
            Self::Share => ("Share Internet access", "Set Traffic from to the output and Internet through to the uplink. Enable Masquerade. Review the plan and test a client before Commit.", Section::Router),
            Self::Profile => ("Add a WireGuard profile", "Enable VPN and commit if needed. Import a trusted profile. Import saves it immediately. Keep private keys out of logs.", Section::Vpn),
            Self::Chain => ("Choose the VPN path", "In Route settings choose the physical uplink and add the saved profile to the VPN chain. Review the draft together with sharing.", Section::Router),
            Self::Check => ("Check connectivity", "Check the client address, DNS and Internet access. Confirm pending changes before the timer expires. The dashboard shows live counters.", Section::Dashboard),
        }
    }
}

struct Goal {
    title: &'static str,
    steps: &'static [Step],
    monitor: bool,
}

use Step::*;
const GOALS: &[Goal] = &[
    Goal {
        title: "Share Ethernet over Wi-Fi",
        monitor: false,
        steps: &[Ethernet, AccessPoint, Lan, Pool, Share, Check],
    },
    Goal {
        title: "Share Wi-Fi over Ethernet",
        monitor: false,
        steps: &[Wireless, Lan, Pool, Share, Check],
    },
    Goal {
        title: "Create a VPN gateway",
        monitor: false,
        steps: &[Profile, Lan, Pool, Chain, Share, Check],
    },
    Goal {
        title: "Configure a wired router",
        monitor: false,
        steps: &[Ethernet, Lan, Pool, Share, Check],
    },
    Goal {
        title: "Monitor network interfaces",
        monitor: true,
        steps: &[],
    },
    Goal {
        title: "Configure manually",
        monitor: false,
        steps: &[],
    },
];

#[derive(Default)]
pub(super) struct Guide {
    pub open: bool,
    goal: usize,
    step: Option<usize>,
    pub(super) uplink: Option<String>,
    pub(super) quick_role: Option<String>,
    pub(super) role_token: Option<String>,
    pub(super) quick_pending: Option<(String, String, String)>,
    pub(super) output: Option<String>,
}

impl Guide {
    fn current(&self) -> Option<Step> {
        self.step.map(|i| GOALS[self.goal].steps[i])
    }

    fn target(&self) -> Option<&Option<String>> {
        match self.current()? {
            Ethernet | Wireless => Some(&self.uplink),
            AccessPoint | Lan | Pool => Some(&self.output),
            _ => None,
        }
    }
}

fn choose_link(app: &mut TuiApp, forward: bool) {
    let Some(target) = app.guide.target() else {
        return;
    };
    if app.dashboard.interfaces_updated.is_none() {
        return;
    }
    let step = app.guide.current();
    let mut choices = vec![None];
    for status in &app.dashboard.interfaces {
        let link = &status.interface;
        if link.name == "lo"
            || match step {
                Some(Wireless | AccessPoint) => !link.is_wireless,
                Some(Ethernet) => link.is_wireless,
                _ => false,
            }
        {
            continue;
        }
        choices.push(Some(link.name.as_str()));
    }
    let choice = input::move_wrapped(&choices, target.as_deref(), forward).map(str::to_owned);
    if matches!(step, Some(Ethernet | Wireless)) {
        app.guide.uplink = choice;
    } else {
        app.guide.output = choice;
    }
}

pub(super) fn focus_link(app: &mut TuiApp, name: &str) {
    if let Some(i) = app
        .dashboard
        .interfaces
        .iter()
        .position(|s| s.interface.name == name)
    {
        app.interface_ui.selected_interface = i;
    }
    if let Some(i) = app
        .dashboard
        .inventory
        .as_ref()
        .and_then(|v| v.iter().position(|s| s.name == name))
    {
        app.interface_ui.selected_inventory_interface = i;
    }
    if app.screen == Screen::Wifi {
        if let Some(i) = app.wifi.rows.iter().position(|row| row.interface == name) {
            app.wifi.selected_radio = i;
            app.wifi.selected = i;
        } else {
            app.push_message(
                LogLevel::Warn,
                format!("Radio {name} is unavailable. Check the Wi-Fi list before editing."),
            );
        }
    }
}

pub(super) fn available(app: &TuiApp, direct: bool) -> bool {
    !direct
        && app.connected_endpoint.is_none()
        && !app.help_open
        && !app.message_open
        && confirmation::current(app).is_none()
        && app.confirmation.pending.is_none()
        && app.router_ui.router_pending.is_none()
        && match app.screen {
            Screen::Dashboard | Screen::InterfaceList | Screen::DhcpInterfaceList => true,
            Screen::Wifi => !app.wifi.actions_open,
            Screen::Vpn => app.vpn.focus == vpn::VpnFocus::List,
            Screen::Router => !app.router.topology.open && !app.router.recovery_blocks_mutations(),
            _ => false,
        }
}

pub(super) async fn key(app: &mut TuiApp, key: KeyCode, client: &ApiClient) {
    if matches!(key, KeyCode::Left | KeyCode::Right) {
        choose_link(app, key == KeyCode::Right);
        return;
    }
    let guide = &mut app.guide;
    let (selected, count) = match &mut guide.step {
        Some(step) => (step, GOALS[guide.goal].steps.len()),
        None => (&mut guide.goal, GOALS.len()),
    };
    let key = if let KeyCode::Char(number @ '1'..='9') = key {
        let index = number as usize - '1' as usize;
        if index >= count {
            return;
        }
        *selected = index;
        KeyCode::Enter
    } else {
        key
    };
    match key {
        KeyCode::Up | KeyCode::BackTab => *selected = selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Tab => *selected = (*selected + 1).min(count - 1),
        KeyCode::Home => *selected = 0,
        KeyCode::End => *selected = count - 1,
        KeyCode::Esc if guide.step.is_some() => {
            guide.step = None;
            guide.uplink = None;
            guide.output = None;
        }
        KeyCode::Esc | KeyCode::Char('g') | KeyCode::F(2) => guide.open = false,
        KeyCode::Enter => {
            let goal = &GOALS[guide.goal];
            if let Some(i) = guide.step {
                let step = goal.steps[i];
                let target = guide.target().cloned().flatten();
                if let Some(name) = &target {
                    if app.dashboard.interfaces_updated.is_none()
                        || !app
                            .dashboard
                            .interfaces
                            .iter()
                            .any(|s| &s.interface.name == name)
                    {
                        return;
                    }
                }
                guide.open = false;
                navigate_to_section(app, step.detail().2, client, false).await;
                if let Some(name) = target {
                    focus_link(app, &name);
                }
                if step == AccessPoint && app.screen == Screen::Wifi {
                    wifi::quick::start(app, client).await;
                }
                if app.screen == Screen::Router && !app.router.recovery_blocks_mutations() {
                    let pane = if step == Share {
                        router::RouterPane::Sharing
                    } else {
                        router::RouterPane::Routes
                    };
                    router::select_pane(app, pane);
                }
            } else if goal.steps.is_empty() {
                guide.open = false;
                app.screen = Screen::Dashboard;
                app.dashboard_ui.dashboard_pane = if goal.monitor {
                    dashboard::DashboardPane::Statistics
                } else {
                    dashboard::DashboardPane::Traffic
                };
            } else {
                guide.step = Some(0);
                if goal.steps.contains(&AccessPoint) {
                    if let Some(input) = wifi::quick::uplink(app, None) {
                        app.guide.uplink = Some(input);
                        app.guide.step = Some(1);
                    }
                }
            }
        }
        _ => {}
    }
}

pub(super) async fn mouse(app: &mut TuiApp, event: MouseEvent, client: &ApiClient) {
    let action = match event.kind {
        MouseEventKind::ScrollUp => KeyCode::Up,
        MouseEventKind::ScrollDown => KeyCode::Down,
        MouseEventKind::Down(MouseButton::Left) => {
            let Some((_, slot)) = app
                .ui
                .buttons
                .iter()
                .find(|(rect, _)| layout::point_in_rect((event.column, event.row), *rect))
            else {
                return;
            };
            if *slot == GOALS.len() + 1 {
                KeyCode::Right
            } else if *slot == GOALS.len() {
                KeyCode::Esc
            } else {
                if let Some(step) = &mut app.guide.step {
                    *step = *slot;
                } else {
                    app.guide.goal = *slot;
                }
                KeyCode::Enter
            }
        }
        _ => return,
    };
    key(app, action, client).await;
}

fn ports(app: &TuiApp, wireless: bool) -> String {
    if app.dashboard.interfaces_updated.is_none() {
        return "Waiting for current interface data".into();
    }
    let links: Vec<_> = app
        .dashboard
        .interfaces
        .iter()
        .filter(|s| s.interface.name != "lo" && s.interface.is_wireless == wireless)
        .map(|s| {
            format!(
                "{} ({})",
                s.interface.name,
                if s.has_default_route {
                    "default route"
                } else {
                    s.interface.link_state().label()
                }
            )
        })
        .collect();
    if links.is_empty() {
        "None detected".into()
    } else {
        links.join(", ")
    }
}

/// Shorten at a separator and say how much is hidden instead of cutting a name.
fn fit_list(text: String, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    if text.width() <= width {
        return text;
    }
    let items: Vec<_> = text.split(", ").collect();
    (1..items.len())
        .rev()
        .map(|shown| {
            format!(
                "{} +{} more",
                items[..shown].join(", "),
                items.len() - shown
            )
        })
        .find(|line| line.width() <= width)
        .unwrap_or(text)
}

pub(super) fn render(frame: &mut ratatui::Frame<'_>, app: &mut TuiApp) {
    let area = frame.area();
    let (width, height) = (area.width.min(90), 22);
    let area = Rect::new(
        (area.width - width) / 2,
        (area.height - height) / 2,
        width,
        height,
    );
    let row = |y, h| Rect::new(area.x + 3, area.y + y, width - 6, h);
    let guide = &app.guide;
    let goal = &GOALS[guide.goal];
    let title = if guide.step.is_some() {
        goal.title
    } else {
        "What would you like to do?"
    };
    frame.render_widget(layout::panel("Setup"), area);
    frame.render_widget(
        Paragraph::new(title).style(Style::default().fg(theme::ACCENT)),
        row(1, 1),
    );
    for (y, label, wifi) in [(3, "Wi-Fi", true), (4, "Other links", false)] {
        frame.render_widget(
            Paragraph::new(format!(
                "{label:13}{}",
                fit_list(ports(app, wifi), usize::from(width - 6).saturating_sub(13))
            )),
            row(y, 1),
        );
    }
    let selected = guide.step.unwrap_or(guide.goal);
    let labels: Vec<_> = if guide.step.is_some() {
        goal.steps.iter().map(|step| step.detail().0).collect()
    } else {
        GOALS.iter().map(|goal| goal.title).collect()
    };
    let no_radio = app.dashboard.interfaces_updated.is_some()
        && !app
            .dashboard
            .interfaces
            .iter()
            .any(|s| s.interface.is_wireless);
    for (i, label) in labels.into_iter().enumerate() {
        let blocked = guide.step.is_none()
            && no_radio
            && GOALS[i]
                .steps
                .iter()
                .any(|step| matches!(step, Wireless | AccessPoint));
        let label = if blocked {
            format!("{label}  (no Wi-Fi adapter)")
        } else {
            label.to_owned()
        };
        let style = if i == selected {
            super::layout::selected_row()
        } else if blocked {
            Style::default().fg(theme::MUTED)
        } else {
            Style::default()
        };
        let rect = row(6 + i as u16, 1);
        frame.render_widget(
            Paragraph::new(format!(
                "{} {}   {label}",
                if i == selected { "▶" } else { " " },
                i + 1
            ))
            .style(style),
            rect,
        );
        app.ui.buttons.push((rect, i));
    }
    let mut warning = None;
    if let Some(target) = guide.target() {
        let name = target.as_deref().unwrap_or("Choose in editor");
        let rect = row(12, 1);
        frame.render_widget(
            Paragraph::new(format!("  ←/→  Focus: {name}"))
                .style(Style::default().fg(theme::ACCENT)),
            rect,
        );
        app.ui.buttons.push((rect, GOALS.len() + 1));
        if let Some(name) = target {
            let status = app
                .dashboard
                .interfaces
                .iter()
                .find(|s| &s.interface.name == name);
            if app.dashboard.interfaces_updated.is_none() || status.is_none() {
                warning = Some("Selected link unavailable. Use the arrows to choose another link.");
            } else if matches!(guide.current(), Some(AccessPoint | Lan | Pool))
                && (status.is_some_and(|s| s.has_default_route)
                    || guide.uplink.as_ref() == Some(name))
            {
                warning = Some("This may be your uplink. Choose a separate output to keep access.");
            }
        }
    }
    let detail = match guide.step {
        Some(i) => goal.steps[i].detail().1,
        None => "Choose a task to see its steps. Opening a step does not apply changes. Keep your management connection available.",
    };
    frame.render_widget(Paragraph::new(detail).wrap(Wrap { trim: true }), row(13, 3));
    let hint = if let Some(warning) = warning {
        warning
    } else if !app.dashboard.pending_network_changes.is_empty() {
        "Pending changes exist. Close setup and check Dashboard [p] first."
    } else if app.dashboard.error.is_some() {
        "Some observations are unavailable. Check the dashboard before applying."
    } else if goal
        .steps
        .iter()
        .any(|step| matches!(step, Wireless | AccessPoint))
        && app.dashboard.interfaces_updated.is_some()
        && !app
            .dashboard
            .interfaces
            .iter()
            .any(|s| s.interface.is_wireless)
    {
        "No Wi-Fi interface detected. Check the adapter and driver."
    } else if goal.steps.first() == Some(&Ethernet)
        && !goal.steps.contains(&AccessPoint)
        && app.dashboard.interfaces_updated.is_some()
        && app
            .dashboard
            .interfaces
            .iter()
            .filter(|s| !s.interface.is_wireless && s.interface.name != "lo")
            .count()
            < 2
    {
        "Use separate input and output links. Check the second Ethernet adapter."
    } else if guide.step.is_some() {
        "After each step, return with g and select the next one."
    } else {
        "Open this guide again with g from the dashboard."
    };
    frame.render_widget(
        Paragraph::new(hint)
            .style(Style::default().fg(theme::WARN))
            .wrap(Wrap { trim: true }),
        row(16, 2),
    );
    let back = if guide.step.is_some() {
        "[Esc  Back]"
    } else {
        "[Esc  Skip]"
    };
    let rect = row(19, 1);
    frame.render_widget(
        Paragraph::new(format!(
            "{back}     ↑/↓ Select     Enter or click to open     g Close"
        )),
        rect,
    );
    app.ui
        .buttons
        .push((Rect::new(rect.x, rect.y, back.len() as u16, 1), GOALS.len()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn draw(app: &mut TuiApp, width: u16, direct: bool) -> String {
        let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
        term.draw(|frame| super::super::render(frame, app, direct))
            .unwrap();
        term.backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    fn click(rect: Rect) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: rect.y,
            column: rect.x,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[tokio::test]
    async fn guide_handles_clicks_resize_and_keyboard_without_leaking_actions() {
        let mut app = TuiApp::default();
        let client = ApiClient::new("/unused");
        draw(&mut app, 80, false);
        let button = app.ui.setup_button.unwrap();
        handle_mouse(&mut app, click(button), &client, false).await;
        assert!(draw(&mut app, 80, false).contains("What would you like to do?"));
        assert!(app.ui.tabs.is_empty());
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &client,
            false,
        )
        .await;
        assert_eq!(app.screen, Screen::Dashboard);
        let wired = app.ui.buttons[3].0;
        handle_mouse(&mut app, click(wired), &client, false).await;
        assert!(draw(&mut app, 80, false).contains("Check the wired uplink"));
        assert!(draw(&mut app, 64, false).contains("80x24"));
        assert!(app.ui.buttons.is_empty());
        assert!(draw(&mut app, 100, false).contains("Check the wired uplink"));
        handle_key(&mut app, KeyCode::Enter, &client, false).await;
        assert_eq!(app.screen, Screen::InterfaceList);
        assert!(!app.guide.open);
        handle_key(&mut app, KeyCode::F(2), &client, false).await;
        handle_key(&mut app, KeyCode::Esc, &client, false).await;
        assert!(draw(&mut app, 80, false).contains("Configure manually"));
        handle_key(&mut app, KeyCode::Esc, &client, false).await;
        assert!(!app.guide.open);
    }

    #[tokio::test]
    async fn selected_port_survives_reorder_but_cannot_target_a_missing_link() {
        let mut app = TuiApp::default();
        let client = ApiClient::new("/unused");
        app.dashboard.interfaces_updated = Some(Instant::now());
        for (index, name) in ["eth0", "eth1"].into_iter().enumerate() {
            app.dashboard.interfaces.push(InterfaceStatus {
                interface: traffic_masq_protocol::NetworkInterfaceView {
                    name: name.into(),
                    index: index as u32 + 1,
                    is_up: true,
                    carrier: None,
                    is_wireless: false,
                    rx_bytes: 0,
                    tx_bytes: 0,
                },
                restoring: None,
                owned_ipv4_addresses: None,
                ipv4_addresses: vec![],
                has_default_route: false,
            });
        }
        draw(&mut app, 80, false);
        for k in [KeyCode::F(2), KeyCode::Enter, KeyCode::Right] {
            handle_key(&mut app, k, &client, false).await;
        }
        app.dashboard.interfaces.reverse();
        handle_key(&mut app, KeyCode::Enter, &client, false).await;
        assert_eq!(
            interfaces::selected_interface_name(&app).as_deref(),
            Some("eth0")
        );
        handle_key(&mut app, KeyCode::F(2), &client, false).await;
        app.dashboard.interfaces.pop();
        assert!(draw(&mut app, 80, false).contains("Selected link unavailable"));
        handle_key(&mut app, KeyCode::Enter, &client, false).await;
        assert!(app.guide.open);
    }

    #[tokio::test]
    async fn number_shortcuts_open_the_selected_task_and_ignore_missing_steps() {
        let mut app = TuiApp::default();
        let client = ApiClient::new("/unused");
        draw(&mut app, 80, false);
        for k in [KeyCode::F(2), KeyCode::Char('2'), KeyCode::Char('9')] {
            handle_key(&mut app, k, &client, false).await;
        }
        assert!(draw(&mut app, 80, false).contains("Check the Wi-Fi uplink"));
        handle_key(&mut app, KeyCode::Esc, &client, false).await;
        handle_key(&mut app, KeyCode::Char('5'), &client, false).await;
        assert!(!app.guide.open);
        assert_eq!(
            app.dashboard_ui.dashboard_pane,
            dashboard::DashboardPane::Statistics
        );

        for k in [KeyCode::F(2), KeyCode::Char('3')] {
            handle_key(&mut app, k, &client, false).await;
        }
        assert!(draw(&mut app, 80, false).contains("Add a WireGuard profile"));
        handle_key(&mut app, KeyCode::Esc, &client, false).await;
        handle_key(&mut app, KeyCode::Char('6'), &client, false).await;
        assert!(!app.guide.open);
        assert_eq!(
            app.dashboard_ui.dashboard_pane,
            dashboard::DashboardPane::Traffic
        );
    }

    #[test]
    fn guide_stays_out_of_direct_remote_and_editing_modes() {
        let mut app = TuiApp::default();
        draw(&mut app, 80, true);
        assert!(app.ui.setup_button.is_none());
        app.connected_endpoint = Some("https://example.test".into());
        assert!(!available(&app, false));
        app.connected_endpoint = None;
        app.screen = Screen::InterfaceEditor;
        assert!(!available(&app, false));
    }
}
