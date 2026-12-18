use super::*;
use crate::state::overrides::InterfaceOverride;

const FILE: &str = r#"
[network.interfaces.lan0]
role = "output"
managed = true
ipv4 = "192.168.10.1/24"

[network.interfaces."lan0.5"]
role = "output"
managed = true
ipv4 = "192.168.5.1/24"

[security]
rollback_timeout_seconds = 90
"#;

/// The file above over the built-in defaults for the other required sections.
fn base() -> (AppConfig, Value) {
    let file: Value = toml::from_str(FILE).unwrap();
    let mut merged = serde_json::to_value(AppConfig::default()).unwrap();
    for (section, value) in file.as_object().unwrap() {
        merged[section] = value.clone();
    }
    (serde_json::from_value(merged).unwrap(), file)
}

fn find<'a>(settings: &'a [Setting], name: &str) -> &'a Setting {
    settings
        .iter()
        .find(|setting| setting.name == name)
        .unwrap_or_else(|| panic!("{name} is missing"))
}

fn resolve(overrides: &RuntimeOverrides) -> Vec<Setting> {
    let (base, file) = base();
    let effective = overrides.effective_config(&base).unwrap();
    settings(&base, &file, overrides, &effective).unwrap()
}

#[test]
fn every_setting_names_its_origin() {
    let (base, _) = base();
    let mut saved = base.network.interfaces["lan0"].clone();
    saved.ipv4 = None;
    let mut overrides = RuntimeOverrides {
        vpn_enabled: Some(false),
        ..Default::default()
    };
    overrides.interfaces.insert(
        "lan0".into(),
        InterfaceOverride {
            config: saved,
            allow_management_change: false,
            dhcp_client_only: false,
        },
    );
    let settings = resolve(&overrides);

    assert_eq!(
        find(&settings, "security.rollback_timeout_seconds").origin,
        Origin::File
    );
    assert_eq!(find(&settings, "runtime.state_dir").origin, Origin::Default);
    assert_eq!(find(&settings, "vpn.enabled").origin, Origin::Saved);
    assert_eq!(
        find(&settings, r#"network.interfaces."lan0.5".ipv4"#).origin,
        Origin::File
    );
    // The file still has the address, but the saved change removed it.
    let address = find(&settings, "network.interfaces.lan0.ipv4");
    assert_eq!((&address.value, &address.origin), (&None, &Origin::Saved));
    assert_eq!(address.ignored_file_value, Some("192.168.10.1/24".into()));
    // Same value in both places is not a conflict.
    assert_eq!(
        find(&settings, "network.interfaces.lan0.role").ignored_file_value,
        None
    );
    assert!(render_settings(&settings).contains(
        "network.interfaces.lan0.ipv4 = (not set)  # saved in the app; \
         config file has \"192.168.10.1/24\", ignored"
    ));
}

#[test]
fn forgotten_interface_is_reported_instead_of_hidden() {
    let mut overrides = RuntimeOverrides::default();
    overrides.forget_interface("lan0");
    let settings = resolve(&overrides);
    let role = find(&settings, "network.interfaces.lan0.role");
    assert_eq!((&role.value, &role.origin), (&None, &Origin::Saved));
    assert_eq!(role.ignored_file_value, Some("output".into()));
}

/// Guards `is_saved` against a new override that it does not know about.
#[test]
fn everything_an_override_changes_is_attributed_to_it() {
    let (mut base, file) = base();
    base.network.interfaces.clear();
    let overrides = RuntimeOverrides {
        router: Some(crate::config::RouterConfig {
            allow_default_route_change: true,
            ..Default::default()
        }),
        api: Some(crate::config::ApiConfig {
            tcp: Some(Default::default()),
        }),
        security: Some(crate::config::SecurityConfig {
            rollback_timeout_seconds: 33,
        }),
        dhcp_dns_defaults: Some(traffic_masq_protocol::DhcpDnsDefaults {
            servers: vec!["9.9.9.9".parse().unwrap()],
        }),
        vpn_enabled: Some(true),
        standalone_vpn: Some(crate::config::StandaloneVpnIntent {
            profile: Some("office".into()),
        }),
        vpn_mode: Some(crate::config::VpnPolicyMode::Direct),
        ..Default::default()
    };
    let effective = overrides.effective_config(&base).unwrap();
    let before = leaves(&serde_json::to_value(&base).unwrap());
    let resolved = settings(&base, &file, &overrides, &effective).unwrap();
    // Saved with the default value: only the origin shows it.
    assert_eq!(
        find(&resolved, "vpn.policy.default_mode").origin,
        Origin::Saved
    );
    for setting in resolved {
        let unchanged = before.iter().any(|(path, value)| {
            setting_name(path) == setting.name && Some(value) == setting.value.as_ref()
        });
        assert!(unchanged || setting.origin == Origin::Saved, "{setting:?}");
    }
}

#[test]
fn listed_paths_follow_the_configuration() {
    let mut config = AppConfig::default();
    config.runtime.state_dir = "/srv/masq".into();
    let text = render_entries(&entries(&config, Some(Path::new("/srv/masq.toml"))));
    for path in [
        "/srv/masq.toml",
        "/srv/masq/runtime-overrides.json",
        "/srv/masq/wifi",
        "/var/lib/traffic-masq/vpn/wireguard  [vpn.wireguard_config_dir]",
    ] {
        assert!(text.contains(path), "{path}\n{text}");
    }
}
