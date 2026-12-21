//! Follows unconfirmed changes on every screen: the header countdown, and the
//! result once the daemon stops reporting a change this client did not settle.
//!
//! An elapsed timer is never treated as proof of rollback. Every commit raises
//! the saved intent revision, so a change that is gone while the revision has
//! not moved was not saved. Anything else is reported as unknown.
use std::collections::HashMap;

use ratatui::style::Color;
use traffic_masq_protocol::PendingNetworkChange;

use super::{current_unix_time, logs::LogLevel, pending_transactions, theme, TuiApp};

#[derive(Clone)]
struct Watched {
    /// `None` is the router/VPN transaction.
    interface: Option<String>,
    /// Revision read before the change was first reported.
    baseline: Option<u64>,
}

#[derive(Default)]
pub(super) struct Tracker {
    watched: HashMap<String, Watched>,
    /// Waiting for an inventory read made after the change disappeared.
    unresolved: Vec<Watched>,
    last_revision: Option<u64>,
}

impl Tracker {
    pub(super) fn watches(&self, token: &str) -> bool {
        self.watched.contains_key(token)
    }
}

/// This client received the result itself; do not announce it again.
pub(super) fn settle(app: &mut TuiApp, token: &str) {
    app.confirmation.outcome.watched.remove(token);
    pending_transactions::forget_router(app, token);
}

/// Run after each refresh. `revision` is set only if this refresh read it.
pub(super) fn observe(app: &mut TuiApp, revision: Option<u64>) {
    if let Some(revision) = revision {
        // Reads within one refresh run in parallel. Compare only a revision
        // from a later refresh than the one where the change disappeared.
        for change in std::mem::take(&mut app.confirmation.outcome.unresolved) {
            announce(app, &change, revision);
        }
    }
    let network_known = app.dashboard.pending_known;
    let router_known = app.pending_transactions.status_known();
    let mut current: HashMap<String, Option<String>> = HashMap::new();
    if network_known {
        current.extend(
            app.dashboard
                .pending_network_changes
                .iter()
                .map(|change| (change.token.clone(), Some(change.interface.clone()))),
        );
    } else if let Some(change) = &app.confirmation.pending {
        // Applied here, but the daemon was lost before the first status read.
        current.insert(change.token.clone(), Some(change.interface.clone()));
    }
    // The daemon repairs committed router settings under its own transaction.
    // Only a transaction that asked for confirmation is somebody's change.
    let router = app
        .pending_transactions
        .router_deadline()
        .map(|(token, deadline)| (token.to_owned(), deadline.is_some()));
    let tracker = &mut app.confirmation.outcome;
    if let Some((token, confirmable)) = router {
        if confirmable || tracker.watched.contains_key(&token) {
            current.insert(token, None);
        }
    }
    let gone: Vec<_> = tracker
        .watched
        .iter()
        .filter(|(token, change)| {
            !current.contains_key(*token)
                && if change.interface.is_some() {
                    network_known
                } else {
                    router_known
                }
        })
        .map(|(token, _)| token.clone())
        .collect();
    for token in gone {
        tracker.unresolved.extend(tracker.watched.remove(&token));
    }
    for (token, interface) in current {
        let baseline = tracker.last_revision;
        tracker.watched.entry(token).or_insert(Watched {
            interface,
            baseline,
        });
    }
    if revision.is_some() {
        tracker.last_revision = revision;
    }
}

fn announce(app: &mut TuiApp, change: &Watched, revision: u64) {
    let target = change.interface.as_deref().unwrap_or("Router / VPN");
    let restoring = change.interface.as_ref().is_some_and(|name| {
        app.dashboard
            .interfaces
            .iter()
            .any(|status| &status.interface.name == name && status.restoring.is_some())
    });
    let (level, text) = if change.baseline != Some(revision) {
        (
            LogLevel::Warn,
            format!("{target}: the previous change is no longer pending; its outcome is unknown. Check the current settings."),
        )
    } else if restoring {
        (
            LogLevel::Warn,
            format!("{target}: the previous change was not confirmed or saved. Previous settings are still being restored."),
        )
    } else {
        (
            LogLevel::Warn,
            format!("{target}: the previous change was not confirmed, so it was withdrawn and not saved."),
        )
    };
    app.push_sticky_message(level, text);
}

/// Whether the last read of this scope succeeded. Without it a countdown is only
/// an estimate: the daemon that owns the timer may not be running.
pub(super) fn network_contact(app: &TuiApp) -> bool {
    !app.dashboard.pending_unavailable
}

pub(super) fn router_contact(app: &TuiApp) -> bool {
    app.pending_transactions.status_known()
}

/// Shown on confirmation screens instead of a countdown nobody may be running.
pub(super) const NO_CONTACT: &str =
    "No contact with the daemon. The rollback timer is unverified; check the result after reconnecting.";

/// Observed changes and the one just applied here, which no status read has
/// returned yet.
fn network_changes(app: &TuiApp) -> impl Iterator<Item = &PendingNetworkChange> + Clone {
    let observed = &app.dashboard.pending_network_changes;
    observed.iter().chain(
        app.confirmation
            .pending
            .iter()
            .filter(|change| observed.iter().all(|other| other.token != change.token)),
    )
}

fn router_deadline(app: &TuiApp) -> Option<Option<u64>> {
    app.pending_transactions
        .router_deadline()
        .map(|(_, deadline)| deadline)
        .or_else(|| {
            app.router_ui
                .router_pending
                .as_ref()
                .map(|pending| pending.expires_at_unix)
        })
}

/// Countdown or recovery notice for the header of every screen.
pub(super) fn header_label(app: &TuiApp) -> Option<(String, Color)> {
    let changes = network_changes(app);
    let unverified = if !network_contact(app) {
        changes
            .clone()
            .next()
            .map(|change| change.interface.as_str())
    } else {
        None
    }
    .or_else(|| {
        router_deadline(app)
            .filter(|_| !router_contact(app))
            .map(|_| "router")
    });
    if let Some(target) = unverified {
        return Some((format!(" ! {target}: no contact, unconfirmed "), theme::BAD));
    }
    if let Some(change) = changes.clone().find(|change| !change.can_commit()) {
        return Some((
            format!(" ! {}: recovery needed ", change.interface),
            theme::BAD,
        ));
    }
    if app.pending_transactions.recovery_hint().is_some() {
        return Some((" ! Router: check pending ".into(), theme::BAD));
    }
    let network = changes.map(|change| (change.expires_at_unix, change.interface.as_str()));
    let router = router_deadline(app)
        .flatten()
        .map(|deadline| (deadline, "router"));
    let (deadline, target) = network.chain(router).min()?;
    let seconds = deadline.saturating_sub(current_unix_time());
    let text = if seconds == 0 {
        format!(" {target}: rollback due ")
    } else {
        format!(" {target}: rollback in {seconds}s ")
    };
    Some((
        text,
        if seconds > 15 {
            theme::WARN
        } else {
            theme::BAD
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{
        dashboard::{accept_update, DashboardData},
        render, Screen,
    };
    use ratatui::{backend::TestBackend, Terminal};

    fn change() -> PendingNetworkChange {
        PendingNetworkChange {
            token: "token".into(),
            interface: "lan1".into(),
            rollback_timeout_seconds: 60,
            expires_at_unix: current_unix_time() + 40,
            phase: Default::default(),
            last_error: None,
            recovery_progress: None,
        }
    }

    fn pending_app() -> TuiApp {
        let mut app = TuiApp::default();
        app.dashboard.pending_known = true;
        observe(&mut app, Some(7));
        app.dashboard.pending_network_changes = vec![change()];
        observe(&mut app, Some(7));
        app
    }

    #[test]
    fn unchanged_revision_reports_an_unsaved_change_on_any_screen() {
        let mut app = pending_app();
        app.screen = Screen::Log;
        app.dashboard.pending_network_changes.clear();
        observe(&mut app, Some(7));
        assert!(app.message.is_none(), "wait for a later revision read");
        observe(&mut app, None);
        assert!(app.message.is_none(), "a failed read proves nothing");
        observe(&mut app, Some(7));
        assert!(app.message.as_deref().unwrap().contains("not saved"));
        app.message = None;
        observe(&mut app, Some(7));
        assert!(app.message.is_none(), "announced once");
    }

    #[test]
    fn changed_or_unknown_revision_never_claims_rollback() {
        for (baseline, later) in [(Some(7), 8), (None, 7)] {
            let mut app = TuiApp::default();
            app.dashboard.pending_known = true;
            observe(&mut app, baseline);
            app.dashboard.pending_network_changes = vec![change()];
            observe(&mut app, baseline);
            app.dashboard.pending_network_changes.clear();
            observe(&mut app, Some(later));
            observe(&mut app, Some(later));
            assert!(app.message.as_deref().unwrap().contains("unknown"));
        }
    }

    #[test]
    fn unavailable_status_and_local_results_are_not_announced() {
        let mut app = pending_app();
        app.dashboard.pending_known = false;
        app.dashboard.pending_network_changes.clear();
        observe(&mut app, Some(7));
        observe(&mut app, Some(7));
        assert!(app.message.is_none());

        let mut app = pending_app();
        settle(&mut app, "token");
        app.dashboard.pending_network_changes.clear();
        observe(&mut app, Some(8));
        observe(&mut app, Some(8));
        assert!(app.message.is_none());
    }

    #[test]
    fn daemon_repair_is_not_reported_as_an_unconfirmed_change() {
        let mut app = TuiApp::default();
        app.dashboard.pending_known = true;
        observe(&mut app, Some(9));
        for (deadline, announced) in [(None, false), (Some(current_unix_time() + 40), true)] {
            pending_transactions::set_router(&mut app, Some(("token", deadline)));
            observe(&mut app, Some(9));
            // A failed apply loses its deadline but stays the same change.
            pending_transactions::set_router(&mut app, Some(("token", None)));
            observe(&mut app, Some(9));
            pending_transactions::set_router(&mut app, None);
            observe(&mut app, Some(9));
            observe(&mut app, Some(9));
            assert_eq!(app.message.is_some(), announced);
        }
    }

    #[test]
    fn lost_daemon_replaces_the_countdown_and_the_outcome_is_still_reported() {
        // With and without a status read between Apply and the crash.
        for observed in [true, false] {
            let mut app = TuiApp::default();
            let read = |known| DashboardData {
                pending_known: known,
                ..Default::default()
            };
            accept_update(&mut app, read(true));
            observe(&mut app, Some(7));
            app.confirmation.pending = Some(change());
            if observed {
                app.dashboard.pending_network_changes = vec![change()];
                observe(&mut app, Some(7));
            }
            accept_update(&mut app, read(false));
            observe(&mut app, None);
            for screen in [Screen::Log, Screen::PendingChange] {
                app.screen = screen;
                let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
                terminal
                    .draw(|frame| render(frame, &mut app, false))
                    .unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(text.contains("lan1: no contact"), "{text}");
                assert!(!text.contains("rollback in"), "{text}");
                assert_eq!(
                    text.contains("No contact with the daemon"),
                    screen == Screen::PendingChange
                );
            }
            // The daemon is back and has withdrawn the change.
            accept_update(&mut app, read(true));
            assert!(app
                .confirmation
                .outcome
                .watches(&app.confirmation.pending.take().unwrap().token));
            observe(&mut app, Some(7));
            observe(&mut app, Some(7));
            assert!(app.message.as_deref().unwrap().contains("not saved"));
        }
    }

    #[test]
    fn countdown_is_visible_on_other_tabs_at_minimum_width() {
        let mut app = pending_app();
        for screen in [Screen::Log, Screen::Router, Screen::InterfaceList] {
            app.screen = screen;
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal
                .draw(|frame| render(frame, &mut app, false))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(text.contains("lan1: rollback in"), "{text}");
        }
    }
}
