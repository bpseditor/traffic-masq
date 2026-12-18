//! Every fence that unresolved recovery puts in front of network writers.
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::RecoveryState;

// A failed commit must never be compensated using an obsolete in-memory revision.
// This fence lasts for the daemon session. Startup independently reloads the
// authoritative document and commit tokens after storage access is repaired.

impl RecoveryState {
    pub(crate) fn fence_commit(&self, root: &Path, reason: String) {
        self.inner
            .commits
            .lock()
            .expect("commit fence lock")
            .insert(root.to_owned(), reason);
    }
}

// Settings-only writes can leave the document revision uncertain while both
// possible documents carry identical network intent and commit proof. Keep all
// further persistence fenced, without disabling compensation of that network.

impl RecoveryState {
    pub(crate) fn fence_settings(&self, root: &Path, reason: String) {
        self.inner
            .settings
            .lock()
            .expect("settings fence lock")
            .insert(root.to_owned(), reason);
    }

    pub(crate) fn check_persistence(&self, root: &Path) -> Result<()> {
        self.check_commit(root)?;
        if let Some(reason) = self
            .inner
            .settings
            .lock()
            .expect("settings fence lock")
            .get(root)
        {
            anyhow::bail!("state=settings_commit_indeterminate; configuration writes blocked; network recovery remains available; restart to reload settings: {reason}");
        }
        Ok(())
    }

    pub(crate) fn commit_uncertainty(&self, root: &Path) -> Option<String> {
        self.inner
            .commits
            .lock()
            .expect("commit fence lock")
            .get(root)
            .cloned()
    }

    pub(crate) fn check_commit(&self, root: &Path) -> Result<()> {
        if let Some(reason) = self.commit_uncertainty(root) {
            anyhow::bail!("state=commit_indeterminate; mutations and rollback blocked; repair storage access and restart the daemon to resolve persisted commit proof: {reason}");
        }
        Ok(())
    }

    pub fn check_scope(&self, root: &Path, interface: Option<&str>) -> Result<()> {
        self.check_scope_inner(root, interface, None, &[])
    }

    /// An explicit retry may bypass only its own transaction stop, never an
    /// ownership block, another recovery scope, cleanup, or uncertain commit.
    pub fn check_rollback_scope(
        &self,
        root: &Path,
        interface: Option<&str>,
        journal: &Path,
    ) -> Result<()> {
        self.check_scope_inner(root, interface, Some(journal), &[])
    }

    /// Only a router rollback with an independently verified interface set can
    /// take this path. Cleanup and foreign ownership blocks are always global.
    pub(in crate::core) fn check_router_retry(
        &self,
        root: &Path,
        independent: &[PathBuf],
    ) -> Result<()> {
        self.check_scope_inner(
            root,
            None,
            Some(&root.join("router-transaction.json")),
            independent,
        )
    }

    fn check_scope_inner(
        &self,
        root: &Path,
        interface: Option<&str>,
        retry: Option<&Path>,
        independent: &[PathBuf],
    ) -> Result<()> {
        self.check_commit(root)?;
        self.check_runtime_excluding(root, interface, retry, independent)?;
        let cleanup = self
            .inner
            .pending
            .lock()
            .expect("recovery housekeeping lock");
        for path in cleanup.keys().filter(|path| path.starts_with(root)) {
            let scoped = path.parent() == Some(root.join("interface-transactions").as_path());
            let name = path.file_stem().and_then(|name| name.to_str());
            if !scoped || interface.is_none() || name == interface {
                anyhow::bail!("journal={}; state=recovered_but_journal_cleanup_pending; operation=admit_mutation; metadata_safe_to_remove=true", path.display());
            }
        }
        drop(cleanup);
        let guard = self.inner.blocked.lock().expect("recovery scope lock");
        if let Some(scopes) = guard.get(root) {
            for (name, block) in scopes {
                let journal = root
                    .join("interface-transactions")
                    .join(format!("{name}.json"));
                if block.retry_transaction
                    && (retry == Some(journal.as_path()) || independent.contains(&journal))
                    && self.stopped(&journal)
                {
                    continue;
                }
                if interface.is_none_or(|interface| interface == name) {
                    anyhow::bail!("interface={name}; invariant=restore_before_mutation; operation=admit_mutation; metadata_safe_to_remove=false; recovery blocked: {}", block.reason);
                }
            }
        }
        Ok(())
    }
}

impl RecoveryState {
    /// Interface recovery fences must not disable unrelated runtime supervision.
    /// Unscoped journals (for example router transactions) still fence all writers.
    pub(crate) fn check_global_runtime(&self, root: &Path) -> Result<()> {
        let interfaces = root.join("interface-transactions");
        for path in self.stopped_journals(root) {
            if path.parent() != Some(interfaces.as_path()) {
                anyhow::bail!("state=recovery_required; journal={}; automatic recovery stopped; explicit retry required", path.display());
            }
        }
        Ok(())
    }

    pub(in crate::core) fn check_runtime_excluding(
        &self,
        root: &Path,
        interface: Option<&str>,
        except: Option<&Path>,
        independent: &[PathBuf],
    ) -> Result<()> {
        for path in self.stopped_journals(root) {
            if except == Some(path.as_path()) || independent.contains(&path) {
                continue;
            }
            let scoped = path.parent() == Some(root.join("interface-transactions").as_path());
            if !scoped
                || interface.is_none()
                || path.file_stem().and_then(|name| name.to_str()) == interface
            {
                anyhow::bail!("state=recovery_required; journal={}; automatic recovery stopped; explicit retry required", path.display());
            }
        }
        Ok(())
    }
}
