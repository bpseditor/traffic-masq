//! `traffic-masqd paths`: where everything lives and what set each value.
//! Strictly read-only, so it stays usable while the daemon is broken.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use super::init::ServiceStore;
use crate::config::{AppConfig, ResolvedConfig};
use crate::state::overrides::{RuntimeOverrideStore, RuntimeOverrides};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Edit,
    Import,
    App,
    Logs,
    Temporary,
    Installer,
}

impl Access {
    const ALL: [(Self, &'static str); 6] = [
        (Self::Edit, "Edit by hand, then restart the daemon"),
        (
            Self::Import,
            "Put your files here; traffic-masq only reads them",
        ),
        (
            Self::App,
            "Never edit or delete by hand; change through traffic-masq",
        ),
        (Self::Logs, "Read freely; old logs can be deleted"),
        (
            Self::Temporary,
            "Recreated by the daemon; leave alone while it runs",
        ),
        (Self::Installer, "Managed by install and uninstall"),
    ];
}

struct Entry {
    access: Access,
    what: &'static str,
    path: PathBuf,
    /// Setting that moves this path, when there is one.
    setting: Option<&'static str>,
}

fn entries(config: &AppConfig, source: Option<&Path>) -> Vec<Entry> {
    use Access::*;
    let state = &config.runtime.state_dir;
    let mut entries = Vec::new();
    let mut add = |access, what, path: PathBuf, setting| {
        entries.push(Entry {
            access,
            what,
            path,
            setting,
        })
    };
    if let Some(source) = source {
        add(Edit, "configuration", source.to_path_buf(), None);
    }
    add(
        Import,
        "WireGuard files to import",
        config.vpn.wireguard_import_dir.clone(),
        Some("vpn.wireguard_import_dir"),
    );
    add(
        App,
        "all saved state",
        state.clone(),
        Some("runtime.state_dir"),
    );
    add(
        App,
        "changes saved in the app",
        RuntimeOverrideStore::in_state_dir(state)
            .path()
            .to_path_buf(),
        None,
    );
    add(
        App,
        "VPN profiles and keys",
        config.vpn.wireguard_config_dir.clone(),
        Some("vpn.wireguard_config_dir"),
    );
    add(App, "Wi-Fi passwords and records", state.join("wifi"), None);
    add(
        App,
        "access point profiles",
        state.join("ap-profiles"),
        None,
    );
    add(
        App,
        "DHCP server leases",
        config.dhcp.leases_dir.clone(),
        Some("dhcp.leases_dir"),
    );
    add(
        App,
        "device password and sessions",
        config.auth.database_path.clone(),
        Some("auth.database_path"),
    );
    add(
        Logs,
        "logs",
        config.runtime.log_dir.clone(),
        Some("runtime.log_dir"),
    );
    add(
        Temporary,
        "API socket",
        config.runtime.socket_path.clone(),
        Some("runtime.socket_path"),
    );
    add(
        Temporary,
        "PID file",
        config.runtime.pid_path.clone(),
        Some("runtime.pid_path"),
    );
    add(
        Temporary,
        "hostapd files",
        config.wifi.runtime_dir.clone(),
        Some("wifi.runtime_dir"),
    );
    add(
        Temporary,
        "wpa_supplicant files",
        config.wifi_client.runtime_dir.clone(),
        Some("wifi_client.runtime_dir"),
    );
    entries
}

fn presence(path: &Path) -> &'static str {
    match std::fs::symlink_metadata(path) {
        Ok(_) => "",
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "  (does not exist)",
        Err(_) => "  (no access, use sudo)",
    }
}

fn render_entries(entries: &[Entry]) -> String {
    let mut output = String::new();
    for (access, title) in Access::ALL {
        let mut group = entries
            .iter()
            .filter(|entry| entry.access == access)
            .peekable();
        if group.peek().is_none() {
            continue;
        }
        let _ = writeln!(output, "\n{title}:");
        for entry in group {
            let setting = entry
                .setting
                .map(|name| format!("  [{name}]"))
                .unwrap_or_default();
            let _ = writeln!(
                output,
                "  {:<29} {}{setting}{}",
                entry.what,
                entry.path.display(),
                presence(&entry.path)
            );
        }
    }
    output
}

type Leaves = BTreeMap<Vec<String>, Value>;

/// Flatten nested tables. Arrays stay whole because they are replaced whole.
fn leaves(value: &Value) -> Leaves {
    fn walk(value: &Value, path: &mut Vec<String>, output: &mut Leaves) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    path.push(name.clone());
                    walk(value, path, output);
                    path.pop();
                }
            }
            Value::Null => {}
            value => {
                output.insert(path.clone(), value.clone());
            }
        }
    }
    let mut output = Leaves::new();
    walk(value, &mut Vec::new(), &mut output);
    output
}

#[derive(Debug, PartialEq, Eq)]
enum Origin {
    Default,
    File,
    Saved,
    /// Not written anywhere: follows from another setting.
    Derived,
}

#[derive(Debug, PartialEq, Eq)]
struct Setting {
    name: String,
    /// `None` when a saved change removed a value that the file still has.
    value: Option<Value>,
    origin: Origin,
    ignored_file_value: Option<Value>,
}

/// Mirrors what `RuntimeOverrides::effective_config` replaces.
fn is_saved(path: &[String], overrides: &RuntimeOverrides) -> bool {
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    match path.as_slice() {
        ["network", "interfaces", name, rest @ ..] => {
            overrides.suppressed_interfaces.contains(*name)
                || overrides.interfaces.get(*name).is_some_and(|saved| {
                    !saved.dhcp_client_only || rest == ["dhcp_client", "enabled"]
                })
        }
        ["router", ..] => overrides.router.is_some(),
        ["api", ..] => overrides.api.is_some(),
        ["security", ..] => overrides.security.is_some(),
        ["dhcp", "default_dns_servers"] => overrides.dhcp_dns_defaults.is_some(),
        ["vpn", "enabled"] => overrides.vpn_enabled.is_some(),
        ["vpn", "standalone", ..] => overrides.standalone_vpn.is_some(),
        ["vpn", "policy", "default_mode"] => overrides.vpn_mode.is_some(),
        _ => false,
    }
}

fn settings(
    base: &AppConfig,
    file: &Value,
    overrides: &RuntimeOverrides,
    effective: &AppConfig,
) -> Result<Vec<Setting>> {
    let written = leaves(file);
    let base_values = leaves(&serde_json::to_value(base)?);
    let effective_values = leaves(&serde_json::to_value(effective)?);
    let mut paths: Vec<_> = effective_values.keys().collect();
    paths.extend(
        base_values
            .keys()
            .filter(|path| written.contains_key(*path) && !effective_values.contains_key(*path)),
    );
    paths.sort();
    Ok(paths
        .into_iter()
        .map(|path| {
            let value = effective_values.get(path).cloned();
            let in_file = written.contains_key(path);
            let known_interface = path.first().is_none_or(|section| section != "network")
                || path
                    .get(2)
                    .is_some_and(|name| base.network.interfaces.contains_key(name));
            let origin = if is_saved(path, overrides) {
                Origin::Saved
            } else if in_file {
                Origin::File
            } else if known_interface {
                Origin::Default
            } else {
                Origin::Derived
            };
            let ignored_file_value = base_values
                .get(path)
                .filter(|base| in_file && origin == Origin::Saved && Some(*base) != value.as_ref())
                .cloned();
            Setting {
                name: setting_name(path),
                value,
                origin,
                ignored_file_value,
            }
        })
        .collect())
}

/// Spell the name as a TOML key, so a VLAN such as `eth0.10` stays one key.
fn setting_name(path: &[String]) -> String {
    let bare = |key: &str| {
        !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    path.iter()
        .map(|key| {
            if bare(key) {
                key.clone()
            } else {
                Value::from(key.as_str()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn render_settings(settings: &[Setting]) -> String {
    let mut output = String::from("\nSettings and where each one comes from:\n");
    for setting in settings {
        let value = setting
            .value
            .as_ref()
            .map_or_else(|| "(not set)".to_owned(), Value::to_string);
        let origin = match setting.origin {
            Origin::Default => "default",
            Origin::File => "config file",
            Origin::Saved => "saved in the app",
            Origin::Derived => "automatic",
        };
        let ignored = setting
            .ignored_file_value
            .as_ref()
            .map(|value| format!("; config file has {value}, ignored"))
            .unwrap_or_default();
        let _ = writeln!(output, "  {} = {value}  # {origin}{ignored}", setting.name);
    }
    output
}

/// The output is long, so `paths | head` must end quietly.
fn emit(text: &str) -> Result<()> {
    match std::io::Write::write_all(&mut std::io::stdout().lock(), text.as_bytes()) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        result => Ok(result?),
    }
}

/// Print paths first: they remain useful when a saved document cannot be read.
pub async fn show(resolved: &ResolvedConfig) -> Result<()> {
    let config = &resolved.config;
    emit(&format!(
        "Config file: {}\nA change saved in the app wins over the config file.\n",
        resolved.source
    ))?;
    let mut entries = entries(config, resolved.source.path());
    let service = ServiceStore::host().load();
    if let Ok(Some(registration)) = &service {
        entries.extend(registration.installed_paths().map(|path| Entry {
            access: Access::Installer,
            what: "program or service file",
            path: path.to_path_buf(),
            setting: None,
        }));
    }
    emit(&render_entries(&entries))?;
    if let Err(error) = service {
        emit(&format!("\nService files: unknown ({error:#})\n"))?;
    }

    let file = match resolved.source.path() {
        Some(path) => toml::from_str(
            &std::fs::read_to_string(path)
                .with_context(|| format!("failed to read {}", path.display()))?,
        )?,
        None => Value::Null,
    };
    let overrides = RuntimeOverrideStore::in_state_dir(&config.runtime.state_dir)
        .load()
        .await
        .context("cannot tell where settings come from without the saved changes (try sudo)")?;
    let effective = overrides
        .effective_config(config)
        .context("the config file and the saved changes do not form a valid configuration")?;
    emit(&render_settings(&settings(
        config, &file, &overrides, &effective,
    )?))
}

#[cfg(test)]
mod tests;
