//! Prepare a new AP without editing an existing radio configuration.
use super::*;
use crate::tui::{interfaces, setup};
use ipnet::Ipv4Net;
use traffic_masq_protocol::InterfaceRole;

pub(in crate::tui) fn uplink(app: &TuiApp, selected: Option<&str>) -> Option<String> {
    app.dashboard.interfaces_updated?;
    let mut links = app.dashboard.interfaces.iter().filter(|s| {
        !s.interface.is_wireless
            && s.interface.name != "lo"
            && s.interface.link_state() == traffic_masq_protocol::LinkState::Up
            && s.has_default_route
            && !s.ipv4_addresses.is_empty()
            && selected.is_none_or(|name| s.interface.name == name)
    });
    let first = links.next()?;
    links.next().is_none().then(|| first.interface.name.clone())
}

fn subnet(app: &TuiApp) -> Option<Ipv4Net> {
    let routes = app.dashboard.routes.as_ref()?;
    let occupied = app
        .dashboard
        .interfaces
        .iter()
        .flat_map(|s| &s.ipv4_addresses)
        .map(|a| Ipv4Net::new(a.address, a.prefix_len).ok())
        .collect::<Option<Vec<_>>>()?;
    (50..=254)
        .chain(0..50)
        .map(|id| Ipv4Net::new([192, 168, id, 1].into(), 24).unwrap())
        .find(|candidate| {
            let overlaps = |net: &Ipv4Net| {
                net.contains(&candidate.network()) || candidate.contains(&net.network())
            };
            !occupied.iter().any(overlaps)
                && !routes
                    .iter()
                    .any(|r| r.destination.prefix_len() != 0 && overlaps(&r.destination))
        })
}

fn prepare(app: &TuiApp) -> Result<WifiEditor, &'static str> {
    if app.wifi.error.is_some() || app.dashboard.error.is_some() || !app.dashboard.pending_known {
        return Err("Refresh the dashboard and Wi-Fi inventory before quick setup.");
    }
    if app.wifi.ap_disabled {
        return Err("Access point support unavailable. Check hostapd and Wi-Fi settings.");
    }
    if app.router.staged || !app.dashboard.pending_network_changes.is_empty() {
        return Err("Finish pending changes and router drafts before quick setup.");
    }
    let input = uplink(app, app.guide.uplink.as_deref())
        .ok_or("Select a wired Internet port with IPv4 and a default route in Setup.")?;
    let mut radios = app.wifi.rows.iter().filter(|row| {
        row.presence == traffic_masq_protocol::InterfacePresence::Present
            && row.execution_available
            && row.configured.as_ref().is_none_or(|c| {
                c.managed
                    && c.role == InterfaceRole::Output
                    && c.wifi.is_none()
                    && c.dhcp.is_none()
                    && c.ipv4.is_none()
                    && c.wifi_client.is_none()
                    && c.dhcp_client.is_none()
                    && !c.wifi_concurrent
            })
            && row.client.is_none()
            && row.ap.is_none()
            && app
                .guide
                .output
                .as_ref()
                .is_none_or(|name| name == &row.interface)
            && app.dashboard.interfaces.iter().any(|s| {
                s.interface.name == row.interface
                    && s.interface.is_wireless
                    && !s.has_default_route
                    && s.ipv4_addresses.is_empty()
            })
    });
    let radio = radios
        .next()
        .ok_or("No unused Wi-Fi radio. Check the adapter or open Wi-Fi manually.")?;
    if radios.next().is_some() {
        return Err("Several radios available. Press g and select one with the arrows.");
    }
    if app.wifi_ui.ap_drafts.contains_key(&radio.interface) {
        return Err("Open your saved draft in Wi-Fi before starting quick setup.");
    }
    let mut editor = WifiEditor::from_row(radio);
    editor.quick_uplink = Some(input);
    editor.subnet = subnet(app)
        .ok_or("No safe subnet suggestion. Check routes or use manual setup.")?
        .to_string();
    editor.configure_dhcp = true;
    // Some radios (including Pi 5) expose no survey data for hostapd ACS.
    let mut settings = ap_settings(&editor);
    settings.channel = 6;
    editor.radio_settings = Some(settings);
    editor.ssid.clear();
    editor.cursor = 0;
    Ok(editor)
}

pub(in crate::tui) async fn start(app: &mut TuiApp, client: &ApiClient) {
    match prepare(app) {
        Ok(editor) => {
            app.guide.output = Some(editor.interface.clone());
            app.guide.uplink = editor.quick_uplink.clone();
            if app
                .wifi
                .rows
                .iter()
                .any(|r| r.interface == editor.interface && r.configured.is_none())
            {
                let name = editor.interface.clone();
                setup::focus_link(app, &name);
                if interfaces::selected_interface_name(app).as_ref() != Some(&name)
                    || app.interface_ui.interface_drafts.contains_key(&name)
                {
                    app.push_message(
                        LogLevel::Warn,
                        "Check the adapter and existing draft in Interfaces first.",
                    );
                    return;
                }
                app.screen = Screen::InterfaceList;
                interfaces::open_editor(app, client).await;
                if app.screen != Screen::InterfaceEditor {
                    return;
                }
                let Some(form) = app.interface_ui.editor.as_mut() else {
                    return;
                };
                if form.interface != name
                    || form.saved_config.is_some()
                    || form.has_default_route
                    || !form.current_addresses.is_empty()
                    || form.offline_revision.is_some()
                {
                    app.push_message(
                        LogLevel::Warn,
                        "Radio status changed. Review it in Interfaces before continuing.",
                    );
                    return;
                }
                form.role = InterfaceRole::Output;
                form.managed = true;
                form.randomize_mac = false;
                form.cidr.clear();
                app.guide.quick_role = Some(name);
                interfaces::submit_dry_run(app, client).await;
                if app.screen != Screen::Preview {
                    app.guide.quick_role = None;
                }
                return;
            }
            app.wifi_ui.wifi_editor = Some(editor);
            app.screen = Screen::WifiEditor;
        }
        Err(reason) => app.push_message(LogLevel::Warn, reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use traffic_masq_protocol::{
        InterfacePresence, InterfaceStatusView, Ipv4AddressInfoView, NetworkInterfaceView,
    };

    fn lab() -> TuiApp {
        let mut app = TuiApp::default();
        app.dashboard.interfaces_updated = Some(std::time::Instant::now());
        app.dashboard.pending_known = true;
        app.dashboard.routes = Some(vec![]);
        for (index, name, wireless) in [(1, "eth0", false), (2, "wlan0", true)] {
            app.dashboard.interfaces.push(InterfaceStatusView {
                interface: NetworkInterfaceView {
                    index,
                    name: name.into(),
                    is_up: true,
                    carrier: None,
                    is_wireless: wireless,
                    rx_bytes: 0,
                    tx_bytes: 0,
                },
                ipv4_addresses: if wireless {
                    vec![]
                } else {
                    vec![Ipv4AddressInfoView {
                        interface_index: index,
                        address: [192, 168, 50, 5].into(),
                        prefix_len: 24,
                        protocol: None,
                    }]
                },
                restoring: None,
                owned_ipv4_addresses: None,
                has_default_route: !wireless,
            });
        }
        app.wifi.rows.push(WifiRow {
            interface: "wlan0".into(),
            configured: None,
            revision: Some(1),
            presence: InterfacePresence::Present,
            execution_available: true,
            role: WifiRole::Unknown,
            ap: None,
            client: None,
        });
        app
    }

    #[test]
    fn quick_setup_skips_used_subnets_and_rejects_busy_radios() {
        let mut app = lab();
        let editor = prepare(&app).unwrap();
        assert_eq!(editor.subnet, "192.168.51.1/24");
        assert_eq!(editor.quick_uplink.as_deref(), Some("eth0"));
        assert!(editor.configure_dhcp);
        assert_eq!(ap_settings(&editor).channel, 6);
        assert_eq!(editor.security, WifiSecurity::Wpa2);
        app.dashboard.interfaces[1].has_default_route = true;
        assert!(prepare(&app).is_err());
        app.dashboard.interfaces[1].has_default_route = false;
        app.dashboard.interfaces[0].ipv4_addresses[0].prefix_len = 16;
        assert!(prepare(&app).is_err());
        app.dashboard.interfaces[0].ipv4_addresses[0].prefix_len = 24;
        app.dashboard.routes = None;
        assert!(prepare(&app).is_err());
    }

    #[tokio::test]
    async fn review_corrects_invalid_fields_without_sending_or_exposing_password() {
        let mut app = lab();
        let mut editor = prepare(&app).unwrap();
        editor.ssid = "Lab".into();
        editor.passphrase = "short".into();
        editor.field = WifiField::Apply;
        app.wifi_ui.wifi_editor = Some(editor);
        app.screen = Screen::WifiEditor;
        let client = ApiClient::new("/unused");
        for (invalid, replacement) in [
            (WifiField::Passphrase, "example-secure"),
            (WifiField::CountryCode, "lv"),
        ] {
            handle_wifi_editor_key(&mut app, KeyCode::Enter, &client).await;
            let e = app.wifi_ui.wifi_editor.as_mut().unwrap();
            assert!(!e.reviewing);
            assert_eq!(e.field, invalid);
            if invalid == WifiField::Passphrase {
                e.passphrase = replacement.into()
            } else {
                e.country_code = replacement.into()
            }
            e.field = WifiField::Apply;
        }
        handle_wifi_editor_key(&mut app, KeyCode::Enter, &client).await;
        assert!(app.wifi_ui.wifi_editor.as_ref().unwrap().reviewing);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|frame| render_wifi_editor(frame, frame.area(), &mut app))
            .unwrap();
        let text: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!text.contains("example-secure"));
        assert!(text.contains("192.168.51.1/24"));
        handle_wifi_editor_key(&mut app, KeyCode::Esc, &client).await;
        assert!(!app.wifi_ui.wifi_editor.as_ref().unwrap().reviewing);
    }

    #[tokio::test]
    async fn disabled_radio_cannot_commit_but_can_still_roll_back() {
        use traffic_masq_protocol::PendingNetworkChange;
        let change = PendingNetworkChange {
            token: "test".into(),
            interface: "wlan0".into(),
            expires_at_unix: crate::tui::current_unix_time() + 60,
            rollback_timeout_seconds: 60,
            phase: Default::default(),
            recovery_progress: None,
            last_error: None,
        };
        let mock = crate::tui::test_api::mock(vec![
            Response::WifiInventory {
                revision: 2,
                ap_execution_available: true,
                client_execution_available: false,
                interfaces: vec![],
                observation_error: None,
            },
            Response::NetworkChangeRolledBack {
                change: change.clone(),
            },
        ])
        .await;
        let mut app = lab();
        app.screen = Screen::PendingChange;
        app.guide.quick_pending = Some((
            change.token.clone(),
            change.interface.clone(),
            "eth0".into(),
        ));
        app.confirmation.pending = Some(change);
        interfaces::handle_pending_key(&mut app, KeyCode::Enter, &mock.client).await;
        assert!(app.confirmation.pending.is_some());
        assert_eq!(mock.calls.lock().unwrap().len(), 1);
        assert!(app.message.as_deref().unwrap().contains("not ready"));
        interfaces::handle_pending_key(&mut app, KeyCode::Char('r'), &mock.client).await;
        assert!(app.confirmation.pending.is_none());
        assert!(app.guide.quick_pending.is_none());
        assert!(!app.router.staged);
    }
}
