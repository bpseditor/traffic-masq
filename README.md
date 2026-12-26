# traffic-masq — Linux router, Wi-Fi access point and WireGuard gateway

traffic-masq turns a Linux PC or mini PC into an IPv4 router, Wi-Fi access point
or WireGuard VPN gateway, managed through a terminal user interface (TUI).

Share an Internet connection with local devices using NAT and built-in DHCP,
configure a Wi-Fi hotspot with a compatible adapter, or route LAN traffic
through WireGuard tunnels. Manage the daemon locally or connect a remote
terminal client over HTTPS.

![traffic-masq TUI](https://github.com/user-attachments/assets/d24f0fbb-f87d-4c65-8672-7f015a854817)

```text
Internet ── WAN interface ── Linux machine ── LAN interface ── Local devices
                            traffic-masq       or Wi-Fi AP
```

The project has two programs:

- **`traffic-masqd`** is the daemon. It runs as root and configures networking.
- **`traffic-masq`** is the terminal client. It connects to the daemon to show
  network state and edit settings.

The project is under development. Use a spare machine for testing. Networking
is IPv4-only, apart from addresses inside WireGuard profiles.

## What can I use traffic-masq for?

- **Turn a Linux PC into a router:** connect WAN and LAN interfaces, assign
  client addresses with DHCP, and share Internet access through NAT. See
  [wired Internet sharing](#first-setup-share-a-wired-internet-connection).
- **Share Ethernet Internet over Wi-Fi:** configure a compatible wireless
  adapter as an access point with hostapd, then configure DHCP and Internet
  sharing for wireless clients. See [first setup](#first-setup-share-a-wired-internet-connection).
- **Share a Wi-Fi uplink through a separate access point:** connect the upstream
  radio and configure the local AP in **Wi-Fi**, configure its LAN address and
  DHCP pool, then add an Internet sharing rule in **Route**.
- **Set up a WireGuard gateway for LAN devices:** import WireGuard profiles
  and configure VPN policy routing or an ordered VPN chain. See
  [uplink and VPN chains](#uplink-and-vpn-chains).
- **Manage a Linux router from the terminal:** inspect interfaces, configure
  routes and DHCP, manage Wi-Fi, and view recent daemon logs. Use the
  [remote terminal client](#remote-terminal-client) to manage another machine.

## Confirm network changes before keeping them

Interface, router and Wi-Fi connection changes use an **Apply → Commit**
workflow. Apply changes the running network and starts a confirmation timer,
normally 60 seconds. If you lose access and cannot confirm in time, the daemon
schedules rollback. This requires a running daemon; restoration can take longer
while operations finish or recovery retries run.

See [applying and confirming changes](#applying-and-confirming-changes) for
coverage, immediate operations and crash-recovery behavior.

## Quick start

### 1. Build

From the repository root:

```sh
cargo build --release --locked
```

You need Linux, Rust 1.95.0 and a C compiler. The toolchain is pinned in
`rust-toolchain.toml`. Some build targets also need CMake.

The daemon needs `nft` with JSON support and kernel support for the features you
use. For Wi-Fi, install `hostapd` for AP mode or `wpa_supplicant` for client mode.
DHCP server and client are built in. WireGuard uses the kernel's netlink API;
`wireguard-tools` is not needed to run the application.

### 2. Install and start the daemon

```sh
sudo ./target/release/traffic-masqd install
```

For a fresh installation, press **Enter** to choose **Recommended**.
Check the plan and press **Enter** again to install. Press **d** at the
confirmation prompt for the network report and full service files, or **n**
to cancel.

Recommended installs both programs under `/usr/local`, checks routing
dependencies, starts the daemon and enables autostart on supported systems.
It opens the local client for password setup. The current network managers
keep their interfaces.

Choose **Custom** for other paths, package presets, access, startup or
management DHCP. Existing configurations use the detailed installer.

If you skipped startup, start it manually:

```sh
sudo /usr/local/sbin/traffic-masqd start
```

Check that it is running:

```sh
sudo /usr/local/sbin/traffic-masqd status
```

### 3. Choose a task

After you create the device password, choose a task in **Setup**. Use
**↑/↓** to select a step and **Enter** to open its editor. On supported
steps, **←/→** focuses a specific link. The guide does not apply changes.
Review and confirm them in each editor. Use **F2** from a main tab to
return to the guide, or **Esc** to go back or skip it.

If the client did not open automatically, run:

```sh
sudo /usr/local/bin/traffic-masq
```

If you deferred password setup during installation, choose a device password
of at least 12 characters on this first launch. Keep the daemon running and
use the local client as root for this step. There is no default password.

If the installer granted your user socket access, sign out and back in before
running `traffic-masq` without sudo. The client will still ask for the device
password.

By default, a fresh installation leaves all interfaces under their current
owners. On a network with a DHCP server, the installer can configure a free
Ethernet port to obtain a management address. See [installation](docs/usage.md#install).
Configure Internet sharing separately in the TUI.

To inspect interfaces before installing anything, use the read-only mode:

```sh
./target/release/traffic-masq --direct
```

## Updating an existing installation

To update an existing installation after building new release binaries:

```sh
sudo ./packaging/update.sh --dry-run
sudo ./packaging/update.sh
# Or use binaries downloaded by gitcompile.sh:
sudo ./packaging/update.sh --binary-dir ./binaries
```

The script validates the new binaries and existing configuration, stops the
daemon, updates through its native installer and starts it again. Configuration,
saved network settings, credentials and user access are retained. Stopping may
interrupt connectivity according to the configured shutdown policy. See
[service integration](packaging/INIT.md#ownership-updates-and-removal) for custom
paths, updating from release archives and leaving the daemon stopped.

## First setup: share a wired Internet connection

This example uses `wan0` for an interface that already has working Internet
access, and `lan0` for the local network. Substitute your actual interface names.
Both links must be up when you apply a sharing connection.

Before configuring `lan0`, release it from the distribution's network manager.
Competing NetworkManager, networkd or DHCP/Wi-Fi services can reclaim interfaces
and interfere with traffic-masq. See
[network manager conflicts and interface handover](docs/resource-conflicts.md#avoiding-conflicts-with-distribution-network-managers)
for persistent exclusions and checks. The existing externally managed `wan0`
can remain with its current manager in this example.

1. In **Interfaces**, select `lan0`, enable **Configure with traffic-masq**,
   choose role `output` and set an address such as `192.168.50.1/24`. Choose a
   subnet that does not overlap your upstream network. Review, apply and
   confirm the change.
2. In **DHCP Server**, configure a pool on `lan0`, for example
   `192.168.50.100`–`192.168.50.200`, with router `192.168.50.1` and DNS servers
   appropriate for your network. Keep static device addresses outside the pool.
3. In **Route → Internet sharing**, add a connection with **Traffic from** set
   to `lan0`, **Internet through** set to `wan0`, and **Masquerade** enabled.
   Save the connection, then review and apply the draft. Routing activates
   automatically when a sharing rule is configured.
4. Check that a device on `lan0` receives an address and can reach the Internet,
   then choose **Commit** before the confirmation timer expires.

The existing route through `wan0` supplies the upstream gateway. A sharing rule
allows forwarding and NAT; it does not obtain an upstream address or create a
route. Configure those separately if the Linux machine cannot reach the
Internet yet.

In **Interfaces**, **Generate MAC automatically** is enabled for newly configured
interfaces by default; existing configurations retain their MAC policy. To use
a fixed MAC, uncheck the option and enter an address in **Advanced**, or choose
**Generate random MAC** there to generate a fixed address once. See
[MAC policy and rotation rules](docs/configuration.md#interface-mac-address)
for settings, rotation behavior and shared-radio restrictions.

**Settings → Default DNS for new DHCP servers** controls the DNS addresses suggested
for a new DHCP server and used by automatic Wi-Fi AP setup. The default is
`1.1.1.1`. Enter comma-separated IPv4 addresses, or leave the field empty to omit
DNS advertisement. Saving takes effect immediately for new servers and survives
restart. Existing DHCP servers retain their own DNS settings; edit those in
**DHCP Server**.

For a Wi-Fi LAN, configure an access point in **Wi-Fi** as well. Assigning an
address and a DHCP pool to a wireless interface alone does not create an AP.

## Connected devices and DHCP client settings

In **Wi-Fi**, select an output/AP radio and choose **Connected devices**. The
list combines associated client MAC addresses with active DHCP leases from that
interface; devices using static addresses may have no known IP. Available
hostapd counters appear below each client. Press **r** to refresh, or **d** to
request disconnection and then Enter to confirm. Disconnection is temporary;
a client can reconnect. Tab moves between the list and its **Actions** panel.

In **DHCP Client**, select an interface and press **e** or Enter to edit route
metric, default-route installation, DNS requests and Release on shutdown.
The form loads saved settings. Enabling, editing or disabling a DHCP client
requires **Apply → Commit**. Renew and Release/Reacquire run immediately.
If a DHCP default route conflicts with an existing route, traffic-masq selects
the next free higher metric (lower priority) and logs a warning. The effective
metric is retained with the lease across renewals and restart; saved settings
keep the requested metric. To change it from **Route**, select the interface's
`0.0.0.0/0` route marked `traffic-masq (dhcp)`, press **e**, change **Route metric**,
and select **Apply DHCP client settings now**. Existing routes are preserved.
The existing **c** shortcut still enables/resets the client to defaults. Enable
the DHCP Client tab in Settings if it is hidden.

In **Route**, press **h** for readiness diagnostics and confirmed repair of saved
state. Repair applies immediately and has no commit-confirm timer.

## Uplink and VPN chains

Open **Route → Uplink / VPN** or press **u**. Set the physical uplink and
addressing mode: **External** uses an unmanaged Input interface; **DHCP** uses a
managed Input with the DHCP client enabled. Import a WireGuard profile in VPN,
then add it as the exit hop. The daemon currently accepts one hop per chain.

For **WireGuard + rs-wgobfs**, import the WireGuard `.conf` and enter the
forwarding server's **IP**, **port** and **password**. In the daemon's source
file list select a profile and press **Enter**, or choose **Local file**.
Use **arrows/Tab** to focus **rs-wgobfs** and **Enter/Space** to enable it. All three fields are required when
rs-wgobfs is enabled; leave it disabled for ordinary WireGuard.
The client runs inside `traffic-masqd`: it allocates a loopback UDP port and
substitutes that endpoint when configuring WireGuard. The source file and its
`PreUp`/`PostUp` hooks are never modified or executed. No `rs-wgobfs` executable
is needed. The stored profile includes a private `[WgObfs]` section with the
forwarding address and the derived 32-byte key; it is protected like the
WireGuard private key. Forwarding currently requires a single-peer profile.
After a daemon restart, ownership verification precedes restarting the client
and updating the local endpoint. A preserved kernel interface cannot carry
obfuscated traffic while the daemon itself is stopped.

The API's `vpn_import_profile` and `vpn_import_from_source` requests accept an
optional `forwarding` object: `{"ip":"203.0.113.10","port":443,"password":"…"}`.
The external forwarding address is used for the router's VPN endpoint bypass,
so routing host traffic through VPN does not route the obfuscator into itself.

Uplink and VPN chain edits preserve explicit Internet sharing rules. Configure
those rules in **Route → Internet sharing**, including the VPN egress; an uplink
or chain alone grants no forwarding or NAT permissions.
Changes enter the router draft and use the existing Plan → Apply → Commit flow.

Tick **Route router's own traffic through VPN** to send the router's own traffic
(DNS, updates, the daemon's outbound connections) through the chain as well. It
adds a host kill switch and blocks the router's IPv6 except loopback, link-local
and multicast traffic. Tunnel endpoints and local networks stay direct. If a plan fails or you do not Commit in time, it rolls back
like any other router change.

## Daemon logs

In **Log**, press **2** for recent daemon logs (administrator access). Press
**/** to search by text or subsystem name, **l** to cycle severity, **r** to
refresh and **e** to export a private local log report. Up/PgUp pauses following;
End resumes it. Esc returns to the session log. This is a bounded recent window,
not a complete log archive; unavailable data is marked stale.

## Remote terminal client

Configure the daemon's HTTPS listener in Settings → Remote access and restart
the daemon. Initialize its device password locally first. The client verifies
both certificate trust and the server hostname:

```sh
./target/debug/traffic-masq --server https://router.example:8443 --ca-cert /path/to/ca.pem
```

For a self-signed server, use its trusted certificate as the CA file. If omitted,
the client reads `SSL_CERT_FILE` or a system CA bundle. The name/address in the
URL must be covered by the certificate. There is no insecure TLS bypass.

Save destinations without storing passwords in the connection profile:

```sh
traffic-masq --server https://router.example:8443 --ca-cert /path/to/ca.pem --save-connection home
traffic-masq --connection home
traffic-masq --list-connections
traffic-masq --delete-connection home
```

Saving/deleting a connection only changes local profiles and exits. Login uses
the normal device password. Cached sessions are isolated by HTTPS origin and
trusted CA bundle; the selected server appears in the TUI header. The existing
Unix-socket and `--direct` modes remain available.

## Diagnose Internet sharing

The Sharing screen shows saved devices that are currently missing and router
health failures above the connection list, including failures involving other
adapters. Stale or unknown observations are not labeled as missing devices.

A saved LAN adapter that is unplugged and unused by the active sharing, routes
or VPN chain does not prevent sharing on other interfaces. Its interface, DHCP
and AP settings are retained and wait for the device to return. Missing devices
required by an active sharing rule, route, uplink or VPN chain still block that
router intent; unknown observations are reported as errors.

In **Router → Internet sharing**, select a connection and press **d** or choose
**Diagnose** (administrator access). The scrollable report shows saved intent,
transaction state, AP association count, DHCP gateway/DNS and unexpired leases,
interface addresses, overlapping subnets, kernel IPv4 forwarding, routing policy,
client neighbours, live firewall rules/counters and an ICMP probe to `1.1.1.1`
through the selected egress. It changes no network settings. Missing tools,
errors and timeouts are reported as unavailable observations.

A connected phone and a working Internet connection on the router are separate
checks. In AP + client mode, **From** must be the AP virtual interface, while
**Through** is the upstream interface. If `net.ipv4.ip_forward` is `0`, client
packets cannot be routed even when the router itself can reach the Internet.
LAN and upstream subnets must not overlap. DHCP must advertise the AP's router
address and a reachable DNS server; traffic-masq does not provide a DNS resolver.

Run Diagnose again while the phone opens a new website and compare packet
counts. Outbound counts without return traffic suggest an upstream, NAT or
return-path problem; drop counts suggest a route/rule mismatch. Counters are
shared by clients and do not prove a particular phone's connectivity. Other
firewall chains can still drop traffic accepted by traffic-masq. NAT counters
count new flows, not every packet. Counters reset when rules are replaced;
existing rules gain counters on a subsequent sharing configuration change.
The report includes manual packet-capture commands and a client-side checklist
to distinguish gateway, Internet and DNS failures.

## Saved access-point profiles

In **Wi-Fi**, open **Saved AP profiles**, then **Create new profile** or
**Management** to select an existing profile. Set its ID, SSID, security,
password, country, band/channel/width, client options, DHCP policy and optional
IPv4 subnet. IDs use 1–15 ASCII letters, digits, dots, underscores or hyphens.
Choose **Create profile** or **Update profile** to save and return to the list.
Saving does not change the running network; existing profile IDs are fixed.
For a new protected profile, enter its password explicitly. A blank password
while editing retains that profile's saved password.

When the profile list is opened from an output interface, select a profile and
choose **Apply profile**. The target must be managed with an output role.
Verify connectivity and commit the pending change before its deadline.
Deleting a profile requires confirmation and leaves running APs unchanged.
Esc asks before discarding edited AP settings.

Profiles are reusable across radios and include radio/security settings, an
optional subnet and DHCP policy (preserve, enable/configure, or disable).
Applying a stored subnet can change the target's IPv4 address; review it before
reusing a profile on another LAN. Profiles do not contain routing or NAT rules.

The authenticated REST API provides:

- `GET /api/v1/wifi-ap-profiles`: list profiles without passwords.
- `PUT /api/v1/wifi-ap-profiles`: create/update a profile, with `id`, `settings`,
  optional `passphrase`, `clear_passphrase`, `configure_dhcp`, `subnet` and
  `disable_dhcp`.
- `DELETE /api/v1/wifi-ap-profiles/{id}`: delete a saved profile.
- `PUT /api/v1/wifi/{interface}/profile`: apply `{ "profile_id": "guest" }` and
  return the normal pending network-change token for confirmation.

Mutations require administrator access. Profiles persist under
`<state_dir>/ap-profiles/` (directory `0700`, atomic document writes `0600`).
Credentials are stored with the settings so updates cannot split them across
versions; they are omitted from API summaries and redacted from debug output.

## Short reference

### Where to configure things

| TUI section | What it controls |
| --- | --- |
| **Interfaces** | Interface roles, managed IPv4 addresses and address removal |
| **DHCP Server** | Address pools for local devices and leases |
| **DHCP Client** | Obtaining an address from an upstream DHCP server |
| **Route** | Static routes, Internet sharing and topology |
| **Wi-Fi** | Access points, client connections and saved profiles |
| **VPN** | WireGuard profiles, standalone tunnels and VPN settings |
| **Settings** | Application and session preferences |

The Dashboard shows the connection mode, interface count, pending-change count and VPN setting.
DHCP status is available in its dedicated sections. **1 / 2 / Tab** switches
between traffic and detailed statistics; Up/Down selects an interface. The
traffic view plots RX/TX below each interface, with independently scaled graphs.
Short windows hide graphs and use compact rows. **PgUp/PgDn** scrolls detailed statistics at smaller terminal sizes;
Home selects the explicitly labeled sum of all interface counters. These sums
can count forwarded traffic more than once and are not Internet usage totals.
VPN interface/policy state is observed; Internet, DNS and handshake connectivity
are not actively tested by the Dashboard.

In **VPN**, import and select a profile, then press **Enter** or **Connect**.
If VPN is disabled, commit the enablement first, then choose **Connect** again
and commit the connection. **Disconnect** also requires a commit. **Open
profile** shows details and deletion actions.

**Route → Standalone traffic policy** controls Direct/VPN routing and requires
confirmation. It uses forwarding managed outside traffic-masq. Before disabling
VPN in **VPN settings**, commit Direct policy, disconnect the standalone tunnel
and remove any saved router VPN chain.

In **Route**, configure a sharing connection or uplink and use **Plan / Apply**.
Apply and commit the change using the normal rollback timer. There is no global
routing toggle.

In the Route tab, **1 / 2 / 3 / 4** selects Routes, Internet sharing, Topology
or Port forwarding.
Use arrows to select items. In forms, Tab/Shift+Tab moves between fields; on
lists with an **Actions** panel below, Tab switches between the list and the panel. Enter activates the focused control; Esc
returns to the list or leaves the editor. Ctrl+P/Ctrl+N selects the previous/next main
tab; Left/Right also switches tabs when no field or action uses those arrows.
Ctrl+K opens context help and the first-setup checklist. Ctrl+G opens the full operation message; Ctrl+C exits (an in-flight action finishes first) and asks before leaving an unconfirmed change or an unapplied draft. Topology draws configured sharing and observed routes, not a
connectivity test.

### Applying and confirming changes

Interface, router, Wi-Fi Connect/hotspot changes, saved-profile activation, and
operator-triggered Wi-Fi deactivation use **Apply → Commit**. Apply changes the
running network and starts a timer, normally 60 seconds. Commit keeps the change.
If you lose access and cannot confirm, expiry schedules daemon rollback.
Restoration can take longer while admitted operations finish or recovery retries
run. Inspect pending state after a timeout; an indeterminate commit requires
storage repair and restart. See the [recovery runbook](docs/recovery.md).

For an absent saved adapter, intent edits and Wi-Fi deactivation instead save
settings after verified ownership cleanup, without a confirmation timer.

While a transactional apply or router repair is running, press **Esc** or click
the progress status line to request cancellation. Wait for the operation result;
the cancellation acknowledgement alone does not prove restoration. If the result
is uncertain, inspect pending transactions with **p** on Dashboard before another
change. See [the operating guide](docs/usage.md#physical-uplink-and-global-vpn-chain).

DHCP client/server configuration and live Wi-Fi password changes use interface
confirmation. Standalone VPN enable/disable, connect/disconnect and traffic
policy changes use router confirmation. DHCP lease refresh, Wi-Fi
scan/reconnect/reload and station disconnection run immediately. After a daemon
crash, startup recovery checks transaction journals and ownership records.

traffic-masq records the addresses, routes, firewall objects, Wi-Fi processes,
DHCP leases and VPN interfaces it owns. Enabling management on an interface
does not give it ownership of settings created by another network manager.

### Configuration and files

The default configuration is `/etc/traffic-masq/config.toml`. Use
[`examples/config.toml`](examples/config.toml) as a reference; replace its
interface names and addresses before using it.

```sh
sudo traffic-masqd config path      # Show the selected configuration path
sudo traffic-masqd config show      # Print the selected configuration
sudo traffic-masqd config validate  # Check the configuration
sudo traffic-masqd paths            # Show all files and where each setting comes from
```

To select another file, pass the global option before the command:

```sh
sudo traffic-masqd --config /path/to/config.toml start
```

[Where everything is and what you may touch](docs/files.md) lists every file on one page.

## Reset to defaults

To clear traffic-masq configuration and persistent application state without uninstalling it, preview and run:

```sh
sudo traffic-masqd reset --dry-run
sudo traffic-masqd reset
```

For a normal reset the daemon must be running and healthy: it restores traffic-masq-owned network state and acknowledges successful cleanup before recovery journals are removed. Logs and service registration are preserved; the daemon remains stopped until `sudo traffic-masqd start`. After a reboot, an intentional offline reset can be performed with `--force-offline`.

## Service commands

```sh
sudo traffic-masqd status
sudo traffic-masqd logs --follow
sudo traffic-masqd stop
sudo traffic-masqd start
```

To remove the installation:

```sh
sudo traffic-masqd uninstall --dry-run
sudo traffic-masqd uninstall
```

Uninstall stops the daemon and removes installed binaries and service files.
It keeps configuration, passwords, state, logs and dependency packages.

## Frequently asked questions

### Can I turn a Linux mini PC into a router with traffic-masq?

Yes. A typical wired setup uses one interface for the Internet uplink and another
for local devices. Configure the LAN address, a DHCP pool and an Internet sharing
rule with masquerading. The uplink needs a working address and route. See
[first setup](#first-setup-share-a-wired-internet-connection).

### Can I share a wired Internet connection over Wi-Fi?

Yes, with a Linux-compatible adapter that supports AP mode and hostapd installed.
Configure the access point, its LAN address and DHCP pool, then add an Internet
sharing rule through the wired uplink. For a Wi-Fi uplink and local AP, use separate radios, or enable
**Input + Output** on a compatible adapter:

1. In **Interfaces**, edit the Wi-Fi input, select **Router role → Input + Output**,
   then Apply and Commit. The driver must advertise simultaneous station + AP support.
2. Connect the input to the upstream network in **Wi-Fi**.
3. The new `ap…` interface appears in **Interfaces** and defaults to a managed
   **Output**. Configure its SSID, password, LAN subnet and DHCP in **Wi-Fi**.
   Explicit saved child settings, including unmanaged or suppressed settings,
   take precedence; check the child's effective configuration if it is not managed.
4. Add the sharing rule from that output to the Wi-Fi input in **Route**.

The AP follows the upstream channel at 20 MHz width and waits for the upstream
connection when it is disconnected. A channel change can interrupt AP clients.
Both directions share airtime. Drivers requiring matching beacon intervals or a
minimum beacon-interval GCD are currently rejected; DFS/no-IR channel restrictions
still apply. Hardware support is checked again when restoring the virtual interface.
To disable the mode, first disable AP/DHCP and unmanage the virtual output, then
switch the adapter back to **Input** (or **None**). Virtual interfaces are recreated after
restart and removed on rollback or shutdown with interface restoration enabled.

### Do LAN devices need WireGuard installed to use the VPN gateway?

No. WireGuard runs on the Linux gateway. Local devices use it as their router,
and the configured VPN traffic policy determines which traffic enters the
tunnel. See [uplink and VPN chains](#uplink-and-vpn-chains).

### Does traffic-masq replace NetworkManager?

traffic-masq manages the interfaces you explicitly assign to it. Release those
interfaces from NetworkManager, systemd-networkd or other network services before
configuring them. An externally managed uplink can stay with its current manager
in the wired sharing example. See
[network manager conflicts and interface handover](docs/resource-conflicts.md#avoiding-conflicts-with-distribution-network-managers).

### What happens if a network change disconnects my terminal session?

For changes covered by Apply → Commit, an unconfirmed change expires and the
running daemon schedules rollback. Some operations apply immediately, and the
timer cannot run while the daemon is stopped. See
[applying and confirming changes](#applying-and-confirming-changes) and the
[recovery runbook](docs/recovery.md).

### Does traffic-masq support IPv6 routing?

Networking is IPv4-only, apart from addresses inside WireGuard profiles.
traffic-masq is under development; use a spare machine for testing.

## More documentation

- [Operating guide](docs/usage.md): installation options, configuration and TUI behavior.
- [Files](docs/files.md): where everything is, what you may touch and which setting wins.
- [Configuration reference](docs/configuration.md): supported TOML fields, defaults and examples.
- [HTTP API](docs/api.md): authentication, endpoints, JSON schemas and commit-confirm flows.
- [Recovery runbook](docs/recovery.md): `TM-REC-xxx` operator procedures for startup-blocking and degraded recovery.
- [External resource conflicts](docs/resource-conflicts.md): ownership evidence, manual actions and diagnostic coverage limits.
- [Service integration](packaging/INIT.md): init systems, updates and service ownership.
- [Security and recovery](SECURITY.md): access control, rollback and recovery policy.
- [Architecture](docs/architecture.md): modules and how network changes are applied.
- [Contributing](CONTRIBUTING.md): find the code and tests for a change, run local checks, and prepare it for review.
- [Releases](docs/release.md): testing and packaging.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo doc --locked --workspace --no-deps
cargo test --locked --workspace --doc
sh packaging/smoke-test.sh
```

Network tests are skipped by default. Run them with
`sh packaging/test-namespaces.sh`; see [test requirements](docs/usage.md#test)
for dependencies and isolation details.

## License

traffic-masq is available under the [MIT License](LICENSE). The bundled test
reference in `vendor/rs-wgobfs` is a separate project under MIT OR Apache-2.0;
see its [provenance](vendor/rs-wgobfs/PROVENANCE.md).

![I can't stop winning — let's go gambling](docs/media/i-can't-stop-winning-lets-go-gambling.gif)
