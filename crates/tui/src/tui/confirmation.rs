//! Shared presentation and input contract for immediate action confirmations.
use super::{
    layout::{panel, UiLayout},
    Screen, TuiApp,
};
use crossterm::event::{Event, KeyCode, MouseEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    text::Line,
    widgets::Paragraph,
};
use std::time::{Duration, Instant};

pub(super) struct Dialog {
    pub(super) title: &'static str,
    pub(super) action: &'static str,
    pub(super) secondary: Option<&'static str>,
    pub(super) lines: Vec<String>,
}

#[derive(Clone, Copy)]
enum Action {
    Execute,
    Cancel,
    Secondary,
}

pub(super) fn key_for_slot(slot: usize) -> Option<KeyCode> {
    match slot {
        slot if slot == Action::Execute as usize => Some(KeyCode::Enter),
        slot if slot == Action::Cancel as usize => Some(KeyCode::Esc),
        slot if slot == Action::Secondary as usize => Some(KeyCode::Delete),
        _ => None,
    }
}

// Only editor exit dialogs opt into quick discard. Esc must keep cancelling
// confirmations for network operations and saved configuration deletion.
pub(super) fn discard_key(app: &TuiApp, dialog: &Dialog) -> Option<KeyCode> {
    if overlay(app) {
        return None;
    }
    match app.screen {
        Screen::InterfaceEditor | Screen::WifiEditor if dialog.secondary.is_some() => {
            Some(KeyCode::Delete)
        }
        Screen::WifiProfileEditor
        | Screen::DhcpEditor
        | Screen::DhcpClientEditor
        | Screen::RouterSettings => Some(KeyCode::Enter),
        _ => None,
    }
}

/// Time an operator needs to notice that the confirmation screen has opened.
const CONFIRMATION_GUARD: Duration = Duration::from_millis(700);

/// Holds back activation on a confirmation screen that has only just appeared.
///
/// Apply and Confirm use the same key. A double press, a held key or input
/// buffered while Apply was running must not commit a change unseen.
#[derive(Debug, Clone, Copy)]
pub(super) struct Guard {
    until: Instant,
}

/// The change whose confirmation screen is open.
pub(super) fn open_token(app: &TuiApp) -> Option<String> {
    match app.screen {
        Screen::PendingChange => app.confirmation.pending.as_ref().map(|c| c.token.clone()),
        Screen::RouterPending => app
            .router_ui
            .router_pending
            .as_ref()
            .map(|pending| pending.token.clone()),
        _ => None,
    }
}

/// Call after each action, once its result has been drawn.
pub(super) fn guard_opened(app: &mut TuiApp, before: Option<&str>, now: Instant) {
    let open = open_token(app);
    if open.is_none() {
        app.confirmation.guard = None;
    } else if open.as_deref() != before {
        app.confirmation.guard = Some(Guard {
            until: now + CONFIRMATION_GUARD,
        });
    }
}

/// Whether to drop this input. Repeated presses extend the wait, so holding
/// the key down never confirms.
pub(super) fn premature(app: &mut TuiApp, input: &Event, now: Instant) -> bool {
    let activates = match input {
        Event::Key(key) => key.code == KeyCode::Enter,
        Event::Mouse(mouse) => matches!(mouse.kind, MouseEventKind::Down(_)),
        _ => false,
    };
    match &mut app.confirmation.guard {
        Some(guard) if activates && now < guard.until => {
            guard.until = now + CONFIRMATION_GUARD;
            true
        }
        _ => false,
    }
}

/// Dialogs that cover the whole terminal, independent of the current screen.
pub(super) fn overlay(app: &TuiApp) -> bool {
    app.confirmation.quit || app.confirmation.force_cancel.is_some()
}

/// What closing the client leaves behind. Empty when nothing needs attention.
fn exit_risks(app: &TuiApp) -> Vec<String> {
    let mut risks = Vec::new();
    if let Some((label, _)) = super::pending_outcome::header_label(app) {
        risks.push(format!(
            "Unconfirmed change —{}. The daemon keeps its timer after you quit.",
            label.trim_end()
        ));
    }
    if app.router.staged {
        risks.push("Your router draft has not been applied and will be lost.".into());
    }
    if !app.interface_ui.interface_drafts.is_empty()
        || app
            .interface_ui
            .editor
            .as_ref()
            .is_some_and(|editor| app.screen == Screen::InterfaceEditor && editor.dirty())
    {
        risks.push("Unsaved interface edits will be lost.".into());
    }
    if !app.wifi_ui.ap_drafts.is_empty() {
        risks.push("Unsaved access point drafts will be lost.".into());
    }
    risks
}

/// Ctrl+C leaves at once unless something would be lost; a second press always leaves.
pub(super) fn request_exit(app: &mut TuiApp) {
    if !app.ui.input_enabled || app.confirmation.quit || exit_risks(app).is_empty() {
        app.should_quit = true;
    } else {
        ask_to_quit(app);
    }
}

pub(super) fn ask_to_quit(app: &mut TuiApp) {
    app.help_open = false;
    app.message_open = false;
    app.confirmation.force_cancel = None;
    app.confirmation.quit = true;
    app.confirmation.confirmation_scroll = 0;
    app.confirmation.confirmation_focus = if exit_risks(app).is_empty() {
        Action::Execute as usize
    } else {
        Action::Cancel as usize
    };
}

pub(super) fn recovery_target(app: &TuiApp) -> Option<(Screen, String)> {
    let token = match app.screen {
        Screen::RouterPending => {
            &app.router_ui
                .router_pending
                .as_ref()
                .filter(|v| v.recovery_required() && !v.commit_indeterminate())?
                .token
        }
        Screen::PendingChange => {
            &app.confirmation
                .pending
                .as_ref()
                .filter(|v| !v.can_commit() && v.can_rollback())?
                .token
        }
        _ => return None,
    };
    Some((app.screen, token.clone()))
}

pub(super) fn current(app: &TuiApp) -> Option<Dialog> {
    if app.confirmation.quit {
        let mut lines = exit_risks(app);
        lines.push("The daemon keeps running and saved network settings stay in place.".into());
        return Some(Dialog {
            title: "Quit traffic-masq?",
            action: "Quit",
            secondary: None,
            lines,
        });
    }
    if let Some((screen, _)) = &app.confirmation.force_cancel {
        let scope = if *screen == Screen::RouterPending {
            "Router: sharing may wait for a missing link or gateway."
        } else {
            "Interface: services must be restored before it can be released."
        };
        return Some(Dialog {
            title: "Force cancel failed change?",
            action: "Force cancel",
            secondary: None,
            lines: vec![
                scope.into(),
                "One final restore may interrupt your connection.".into(),
                "If it fails, the change still ends and the previous state is restored in the background.".into(),
                "Saved configuration will not change. Esc goes back.".into(),
            ],
        });
    }
    match app.screen {
        Screen::WifiProfiles | Screen::WifiApProfiles => super::wifi::profile_delete_dialog(app),
        Screen::WifiEditor => super::wifi::discard_confirmation(app),
        Screen::WifiProfileEditor => super::wifi::profile_exit_confirmation(app),
        Screen::DhcpEditor => super::dhcp::exit_confirmation(app),
        Screen::DhcpClientEditor => super::dhcp_client_editor::exit_confirmation(app),
        Screen::RouterSettings => super::router_settings::exit_confirmation(app),
        Screen::InterfaceEditor => super::interfaces::confirmation(app),
        Screen::RouterHealth => super::router_health::confirmation(app),
        Screen::Settings => super::settings::confirmation(app),
        Screen::WifiStations => super::wifi_stations::confirmation(app),
        Screen::Vpn | Screen::VpnProfile => super::vpn::confirmation(app),
        Screen::Log if app.log_view.logs_clear_confirmation => Some(Dialog {
            secondary: None,
            title: "Clear client log?",
            action: "Clear",
            lines: vec![
                "Target: client log for the current connection".into(),
                "The saved client log history will be cleared. This cannot be undone.".into(),
            ],
        }),
        _ => None,
    }
}

impl Dialog {
    pub(super) fn render(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        ui: &mut UiLayout,
        focus: usize,
        scroll: u16,
    ) {
        let back = if self.action.starts_with("Discard") {
            "Continue editing"
        } else {
            "Cancel"
        };
        self.render_with_back(frame, area, ui, focus, scroll, back);
    }

    pub(super) fn render_with_back(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        ui: &mut UiLayout,
        focus: usize,
        scroll: u16,
        back: &str,
    ) {
        let block = panel(self.title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        // Slots follow `Action`.
        let mut labels = vec![
            self.action,
            if self.secondary.is_some() {
                "Continue editing"
            } else {
                back
            },
        ];
        labels.extend(self.secondary);
        let bar = super::layout::ActionBar::new(inner.width, labels).inline();
        let [body, hint, controls] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(bar.height()),
        ])
        .areas(inner);
        let lines = super::layout::wrap_lines(
            self.lines.iter().cloned().map(Line::from).collect(),
            body.width,
        );
        ui.dialog_max_scroll = lines
            .len()
            .saturating_sub(body.height as usize)
            .min(u16::MAX as usize) as u16;
        let scroll = scroll.min(ui.dialog_max_scroll);
        frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), body);
        frame.render_widget(
            Paragraph::new(super::layout::scroll_hint(
                scroll.into(),
                ui.dialog_max_scroll.into(),
            )),
            hint,
        );
        ui.list_area = None;
        ui.list_count = 0;
        ui.buttons.clear();
        // Three-way dialogs keep the work by default and discard last.
        let destructive = if self.secondary.is_some() {
            Action::Secondary
        } else {
            Action::Execute
        };
        bar.render(frame, controls, ui, Some(focus), &[destructive as usize]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{self, api::client::ApiClient, logs};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    #[tokio::test]
    async fn modal_blocks_navigation_and_supports_both_mouse_actions() {
        for confirm in [false, true] {
            let client = ApiClient::new("/nonexistent.sock");
            let mut app = TuiApp {
                screen: Screen::Log,
                ..Default::default()
            };
            app.push_message(logs::LogLevel::Info, "keep this entry");
            app.log_view.logs_focus = logs::LogFocus::Clear;
            logs::handle_log_key(&mut app, KeyCode::Enter);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            terminal.draw(|f| tui::render(f, &mut app, false)).unwrap();
            for key in [
                KeyCode::Down,
                KeyCode::Left,
                KeyCode::Tab,
                KeyCode::Char('y'),
            ] {
                tui::handle_key(&mut app, key, &client, false).await;
            }
            tui::navigate_to_section(&mut app, tui::Section::Vpn, &client, false).await;
            assert_eq!(app.screen, Screen::Log);
            assert!(app.log_view.logs_clear_confirmation);
            assert_eq!(app.log_view.logs_focus, logs::LogFocus::Clear);
            assert!(tui::layout::help_pairs(&app).contains(&("Enter", "cancel")));
            assert!(app.ui.list_area.is_none());
            assert_eq!(app.ui.buttons.len(), 2);
            let (rect, _) = app.ui.buttons[if confirm { 0 } else { 1 }];
            assert!(rect.bottom() <= 20);
            tui::handle_mouse(
                &mut app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: rect.x,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                },
                &client,
                false,
            )
            .await;
            assert!(!app.log_view.logs_clear_confirmation);
            if confirm {
                assert_eq!(app.log_view.logs.len(), 1);
                assert_eq!(app.log_view.logs[0].message, "Log cleared");
            } else {
                assert_eq!(app.log_view.logs[0].message, "keep this entry");
            }
        }
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use traffic_masq_protocol::PendingNetworkChange;

    fn pending_app(token: &str) -> TuiApp {
        let mut app = TuiApp {
            screen: Screen::PendingChange,
            ..Default::default()
        };
        app.confirmation.pending = Some(PendingNetworkChange {
            token: token.into(),
            interface: "lan0".into(),
            rollback_timeout_seconds: 60,
            expires_at_unix: u64::MAX,
            phase: Default::default(),
            last_error: None,
            recovery_progress: None,
        });
        app
    }

    #[test]
    fn repeated_enter_after_apply_cannot_confirm_the_change() {
        let enter = Event::Key(KeyEvent::from(KeyCode::Enter));
        let start = Instant::now();
        let mut app = pending_app("one");
        guard_opened(&mut app, None, start);
        // A held key keeps repeating well past the first interval.
        let mut now = start;
        for _ in 0..100 {
            assert!(premature(&mut app, &enter, now));
            now += Duration::from_millis(33);
        }
        // Rollback and leaving the screen are never delayed.
        for code in [KeyCode::Char('r'), KeyCode::Esc, KeyCode::Tab] {
            assert!(!premature(&mut app, &Event::Key(code.into()), now));
        }
        now += CONFIRMATION_GUARD;
        assert!(!premature(&mut app, &enter, now));
    }

    #[test]
    fn guard_covers_each_new_change_and_ends_with_the_screen() {
        let enter = Event::Key(KeyEvent::from(KeyCode::Enter));
        let start = Instant::now();
        let later = start + CONFIRMATION_GUARD;
        let mut app = pending_app("one");
        guard_opened(&mut app, None, start);
        // Moving focus on the same screen must not restart the wait.
        guard_opened(&mut app, Some("one"), later);
        assert!(!premature(&mut app, &enter, later));
        app.confirmation.pending.as_mut().unwrap().token = "two".into();
        guard_opened(&mut app, Some("one"), later);
        assert!(premature(&mut app, &enter, later));
        app.screen = Screen::InterfaceList;
        guard_opened(&mut app, Some("two"), later);
        assert!(!premature(&mut app, &enter, later));
    }
}

#[cfg(test)]
mod quit_tests {
    use super::*;
    use crate::tui::{self, api::client::ApiClient};
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn draw(app: &mut TuiApp) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| tui::render(f, app, false)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[tokio::test]
    async fn escape_on_dashboard_asks_and_repeated_escape_stays() {
        let client = ApiClient::new("/must-not-connect.sock");
        let mut app = TuiApp::default();
        draw(&mut app);
        for open in [true, false, true] {
            tui::handle_key(&mut app, KeyCode::Esc, &client, false).await;
            assert_eq!(app.confirmation.quit, open);
            assert!(!app.should_quit);
        }
        assert!(draw(&mut app).contains("Quit traffic-masq?"));
        tui::handle_key(&mut app, KeyCode::Enter, &client, false).await;
        assert!(app.should_quit);
    }

    #[tokio::test]
    async fn ctrl_c_warns_once_about_a_draft_and_leaves_on_the_second_press() {
        let client = ApiClient::new("/must-not-connect.sock");
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        // The open editor must not turn the quit dialog into its discard prompt.
        let mut app = TuiApp {
            screen: Screen::DhcpEditor,
            ..Default::default()
        };
        app.router.staged = true;
        draw(&mut app);
        tui::handle_key_event(&mut app, ctrl_c, &client, false).await;
        assert!(!app.should_quit);
        assert!(draw(&mut app).contains("router draft"));
        tui::handle_key(&mut app, KeyCode::Enter, &client, false).await;
        assert!(
            !app.should_quit,
            "Cancel is focused when work would be lost"
        );
        assert!(!app.confirmation.quit);
        tui::handle_key_event(&mut app, ctrl_c, &client, false).await;
        tui::handle_key_event(&mut app, ctrl_c, &client, false).await;
        assert!(app.should_quit);
    }
}

#[cfg(test)]
mod long_details_tests {
    use super::*;
    use crate::tui::{self, api::client::ApiClient};

    #[tokio::test]
    async fn long_confirmation_details_scroll_without_hiding_buttons() {
        let mut app = TuiApp {
            log_view: crate::tui::state::LogViewState {
                logs_clear_confirmation: true,
                ..Default::default()
            },
            screen: Screen::Log,
            ..Default::default()
        };
        let dialog = Dialog {
            title: "Long details",
            action: "Execute",
            secondary: None,
            lines: vec![
                "long-configuration-path/".repeat(100),
                "Final consequence".into(),
            ],
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &mut app.ui, 0, 0))
            .unwrap();
        assert!(app.ui.dialog_max_scroll > 0);
        app.ui.input_enabled = true;
        tui::handle_key(
            &mut app,
            KeyCode::End,
            &ApiClient::new("/must-not-connect.sock"),
            false,
        )
        .await;
        assert_eq!(
            app.confirmation.confirmation_scroll,
            app.ui.dialog_max_scroll
        );
        terminal
            .draw(|frame| {
                dialog.render(
                    frame,
                    frame.area(),
                    &mut app.ui,
                    0,
                    app.confirmation.confirmation_scroll,
                )
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Final consequence"));
        assert!(text.contains("[Execute]"));
        assert!(text.contains("[Cancel]"));
    }
}

pub(super) fn discard_edits_dialog(title: &'static str, target: String) -> Dialog {
    Dialog {
        title,
        action: "Discard edits",
        secondary: None,
        lines: vec![
            target,
            "Esc or D discards unsaved edits. C continues editing. No changes are applied.".into(),
        ],
    }
}
