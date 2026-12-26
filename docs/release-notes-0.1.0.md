# traffic-masq 0.1.0

This is the first public release of traffic-masq. It turns a Linux PC into an
IPv4 router, Wi-Fi access point or WireGuard gateway that you manage from the
terminal.

I built it so that a bad network change does not have to lock you out. Interface,
router and Wi-Fi connection changes start a confirmation timer. If you lose
access and cannot confirm, the running daemon rolls the change back.

## What you can do with it

- Share a wired or Wi-Fi Internet connection, with NAT and DHCP built in.
- Run a Wi-Fi access point on a compatible adapter.
- Send LAN traffic through WireGuard, including chains of several tunnels and
  wgobfs obfuscation.
- Forward IPv4 ports to devices on your network.
- Manage the router locally or from another machine over HTTPS.

## Install

You need `nft` with JSON support. Wi-Fi also needs `hostapd` for access points or
`wpa_supplicant` for client connections. The prebuilt archive is for Linux x86_64.

Download the archive and its `.sha256` file, then run:

```sh
sha256sum -c traffic-masq-0.1.0-x86_64-unknown-linux-gnu.tar.gz.sha256
tar -xzf traffic-masq-0.1.0-x86_64-unknown-linux-gnu.tar.gz
cd traffic-masq-0.1.0-x86_64-unknown-linux-gnu
sudo ./traffic-masqd install
```

On other architectures, build from source as described in the README.

## Before you start

This is an early release. Try it on a spare machine first, and keep another way
to reach it. Networking is IPv4-only, apart from addresses inside WireGuard
profiles. Port ranges, hairpin NAT and a built-in DNS resolver are not available.

The full list of features and limitations is in `CHANGELOG.md`.

## License

traffic-masq is now under the MIT License, so you can also use it at work and in
commercial projects.

If something breaks, please open an issue with your distribution, network adapter
and the daemon logs. Remove passwords, keys and public addresses first.
