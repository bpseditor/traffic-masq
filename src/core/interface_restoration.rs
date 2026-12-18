//! Interface rollbacks that ended before their snapshot was restored.
//!
//! The transaction is over and fences nothing. Its journal stays on disk as
//! ownership evidence, and ordinary convergence finishes the restoration. This
//! registry holds only the pacing and the cause; a restart rebuilds it from the
//! journal. All changes happen under the interface's runtime lane.
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use tokio::time::Instant;

use super::interface::InterfaceSnapshot;
use super::recovery::RecoveryState;

const RETRY_BASE: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub(crate) struct InterfaceRestoration {
    pub(crate) token: String,
    pub(crate) snapshot: InterfaceSnapshot,
    pub(crate) cause: String,
    next_attempt: Instant,
    delay: Duration,
}

impl InterfaceRestoration {
    /// Time left before convergence may touch the interface again.
    pub(crate) fn wait(&self) -> Duration {
        self.next_attempt.saturating_duration_since(Instant::now())
    }
}

#[derive(Debug, Default)]
pub(super) struct Registry(
    std::sync::Mutex<BTreeMap<(std::path::PathBuf, String), InterfaceRestoration>>,
);

impl Registry {
    fn with<T>(
        &self,
        read: impl FnOnce(&mut BTreeMap<(std::path::PathBuf, String), InterfaceRestoration>) -> T,
    ) -> T {
        read(&mut self.0.lock().expect("interface restoration registry"))
    }
}

impl RecoveryState {
    pub(crate) fn begin_interface_restoration(
        &self,
        root: &Path,
        token: String,
        snapshot: InterfaceSnapshot,
        cause: String,
    ) {
        let key = (root.to_owned(), snapshot.name.clone());
        self.inner.restorations.with(|all| {
            all.insert(
                key,
                InterfaceRestoration {
                    token,
                    snapshot,
                    cause,
                    next_attempt: Instant::now() + RETRY_BASE,
                    delay: RETRY_BASE,
                },
            )
        });
    }

    pub(crate) fn interface_restoration(
        &self,
        root: &Path,
        name: &str,
    ) -> Option<InterfaceRestoration> {
        self.inner
            .restorations
            .with(|all| all.get(&(root.to_owned(), name.to_owned())).cloned())
    }

    pub(crate) fn interface_restorations(&self, root: &Path) -> Vec<InterfaceRestoration> {
        self.inner.restorations.with(|all| {
            all.iter()
                .filter(|((path, _), _)| path == root)
                .map(|(_, restoration)| restoration.clone())
                .collect()
        })
    }

    pub(crate) fn interface_restoration_failed(&self, root: &Path, name: &str, cause: String) {
        self.inner.restorations.with(|all| {
            if let Some(entry) = all.get_mut(&(root.to_owned(), name.to_owned())) {
                entry.cause = cause;
                entry.delay = (entry.delay * 2).min(RETRY_MAX);
                entry.next_attempt = Instant::now() + entry.delay;
            }
        });
    }

    /// The snapshot was restored, or a newer transaction took over its journal.
    pub(crate) fn end_interface_restoration(&self, root: &Path, name: &str) {
        self.inner
            .restorations
            .with(|all| all.remove(&(root.to_owned(), name.to_owned())));
    }
}
