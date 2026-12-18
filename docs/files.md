# Where everything is and what you may touch

For the locations used by your installation and the origin of every setting, run:

```sh
sudo traffic-masqd paths
```

The command only reads, and works while the daemon is stopped or broken. If you
start the daemon with `--config`, pass the same option here.

## Which setting wins

1. A change saved in the terminal client or through the API
2. The configuration file
3. The built-in default

If you edit the file and nothing changes, a saved change probably overrides it.
`paths` shows this case:

```text
network.interfaces.lan0.ipv4 = "192.168.20.1/24"  # saved in the app; config file has "192.168.10.1/24", ignored
```

`automatic` marks a setting that follows from another one, such as the virtual
access point of an Input + Output interface. The command shows saved settings:
a change still waiting for confirmation is not listed, and API access or security
changes can need a restart before they take effect.

A saved interface replaces that interface's whole section of the file, and saved
router settings replace all of `[router]`. To return one interface to the file,
use **Restore settings from file** in its editor.

## You may edit

| What | Default location |
| --- | --- |
| Configuration | `/etc/traffic-masq/config.toml` |
| WireGuard files to import | `/etc/wireguard` |
| Wi-Fi password and certificate files that you created | Wherever the configuration points |

After editing the configuration, run `sudo traffic-masqd config validate`, then
`sudo traffic-masqd restart`. An imported WireGuard profile is a copy: editing
the original does not change it.

## Change only through traffic-masq

Never edit or delete these by hand, even when the daemon is stopped. They hold
saved settings, secrets and the records needed to undo network changes safely.

| What | Default location |
| --- | --- |
| All state | `/var/lib/traffic-masq` |
| Changes saved in the client or API | `/var/lib/traffic-masq/runtime-overrides.json` |
| VPN profiles and keys | `/var/lib/traffic-masq/vpn/wireguard` |
| Wi-Fi passwords, client profiles and process records | `/var/lib/traffic-masq/wifi` |
| Access point profiles | `/var/lib/traffic-masq/ap-profiles` |
| DHCP server leases | `/var/lib/traffic-masq/dhcp/leases` |
| DHCP client leases | `/var/lib/traffic-masq/dhcp-client` |
| Device password and sessions | `/var/lib/traffic-masq/auth.sqlite3` |
| Unfinished changes and ownership records | `interface-transactions`, `address-ownership`, `wifi-concurrent`, `router-*.json` and other files in the state directory |

To start over, use `sudo traffic-masqd reset`. If the daemon refuses to start,
follow the [recovery runbook](recovery.md).

## You may read

Logs are in `/var/log/traffic-masq`; `sudo traffic-masqd logs` prints them. Old log
files can be deleted.

## Leave alone

| What | Default location |
| --- | --- |
| Socket, PID file, locks, generated Wi-Fi files | `/run/traffic-masq`; recreated by the daemon |
| Programs | `/usr/local/sbin/traffic-masqd`, `/usr/local/bin/traffic-masq` |
| Service files | `/etc/traffic-masq/service-*` and the unit or script of your init system |
| Client sessions and saved connections | `~/.local/state/traffic-masq/client` in the home of the user running the client |

Install and uninstall manage programs and service files. They refuse to replace a
service file that was edited by hand.

## Back up

Stop the daemon, then copy the configuration and the whole state directory
together. The copy contains passwords and private keys. Include any Wi-Fi password
and certificate files that you created. Restore only onto the same machine and
version: the state refers to its network interfaces.
