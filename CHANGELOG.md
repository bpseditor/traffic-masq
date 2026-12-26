# Changelog

Notable changes to traffic-masq are listed here by release.

## [0.1.0] - Unreleased

First public release.

### Added

- **Router:** IPv4 Internet sharing with NAT, static routes, port forwarding
  and on-demand sharing diagnostics.
- **DHCP:** built-in server and client, with configurable DNS defaults, client
  hostnames and route metrics.
- **Wi-Fi:** access points through hostapd, client connections through
  wpa_supplicant, and saved profiles for both. Compatible adapters can receive
  and share Wi-Fi on one radio.
- **WireGuard:** profile import and editing, VPN policy routing, ordered VPN
  chains, autoconnect and native wgobfs obfuscation.
- **Interfaces:** address, role and MAC address management, including a random
  MAC per connection session. Settings can be saved while a device is absent.
- **Apply → Commit:** interface, router and Wi-Fi connection changes roll back
  if they are not confirmed in time. Recovery continues after a daemon restart.
- **Terminal client:** guided setup, dashboard, keyboard and mouse navigation,
  a read-only `--direct` mode and remote management over HTTPS.
- **Installation:** interactive installer, update and uninstall scripts, and
  service files for systemd, OpenRC, runit and SysV init.

### Changed

- The license is now MIT. It replaces the Traffic Masq Community License 1.0,
  which did not allow commercial or organizational use.

### Known limitations

- Networking is IPv4-only, apart from addresses inside WireGuard profiles.
- Port forwarding does not support port ranges or hairpin NAT.
- traffic-masq does not provide a DNS resolver.
- Rollback cannot run while the daemon is stopped.
- Receiving and sharing Wi-Fi on one radio depends on the adapter and driver.
  Both directions share airtime.
- Automated checks do not cover physical Wi-Fi hardware.
