//! Boxed topology: local networks on the left, exits on the right, one group
//! per exit. Edges are configured sharing rules, not a probed packet path.
use std::collections::HashMap;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use traffic_masq_protocol::{
    hop_interface_name, ForwardingConfigView, InterfaceConfigView, InterfaceRole,
    InterfaceStatusView, RouteStatusView,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::note;
use crate::tui::{interface_status, theme, TuiApp};

/// Space between the columns: label, shared vertical wire, arrow.
const GUTTER: usize = 16;
const BUS: usize = 10;
const INTERNET: &str = "┄ Internet";
const MAX_BOX: usize = 38;
/// Below this the boxes cannot hold an address; use the text view.
pub(super) const MIN_WIDTH: u16 = 70;

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

fn clip(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut result = String::new();
    for grapheme in text.graphemes(true) {
        if result.width() + grapheme.width() >= width {
            break;
        }
        result.push_str(grapheme);
    }
    result.push('…');
    result
}

/// Character grid. A wide grapheme owns its cell and blanks the next one.
struct Canvas {
    rows: Vec<Vec<(String, Style)>>,
}

impl Canvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            rows: vec![vec![(" ".into(), Style::default()); width]; height],
        }
    }

    fn put(&mut self, mut x: usize, y: usize, text: &str, style: Style) {
        for grapheme in text.graphemes(true) {
            let width = grapheme.width();
            if width == 0 || x + width > self.rows[y].len() {
                continue;
            }
            self.rows[y][x] = (grapheme.into(), style);
            for cell in &mut self.rows[y][x + 1..x + width] {
                *cell = (String::new(), style);
            }
            x += width;
        }
    }

    fn into_lines(self) -> impl Iterator<Item = Line<'static>> {
        self.rows.into_iter().map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (text, style) in row {
                match spans.last_mut() {
                    Some(last) if last.style == style => last.content.to_mut().push_str(&text),
                    _ => spans.push(Span::styled(text, style)),
                }
            }
            Line::from(spans)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Up,
    Broken(&'static str),
    Unknown,
}

impl Link {
    fn of(app: &TuiApp, name: &str) -> Self {
        match interface_status::link_label(app, name) {
            "up" => Self::Up,
            "down" => Self::Broken("down"),
            "no link" => Self::Broken("no link"),
            "missing" => Self::Broken("missing"),
            _ => Self::Unknown,
        }
    }

    fn marker(self) -> (&'static str, Color) {
        match self {
            Self::Up => ("●", theme::GOOD),
            Self::Broken(_) => ("✕", theme::BAD),
            Self::Unknown => ("?", theme::WARN),
        }
    }
}

struct Node {
    name: String,
    link: Link,
    external: bool,
    related: bool,
    lines: Vec<(String, Color)>,
}

impl Node {
    fn height(&self) -> usize {
        self.lines.len() + 2
    }

    fn draw(&self, canvas: &mut Canvas, x: usize, y: usize, width: usize) {
        let border = Style::default().fg(match self.link {
            Link::Broken(_) => theme::BAD,
            _ if self.related => theme::ACCENT,
            _ => theme::BORDER,
        });
        let last = y + self.height() - 1;
        canvas.put(x, y, &format!("╭{}╮", "─".repeat(width - 2)), border);
        canvas.put(x, last, &format!("╰{}╯", "─".repeat(width - 2)), border);
        for row in y + 1..last {
            canvas.put(x, row, "│", border);
            canvas.put(x + width - 1, row, "│", border);
        }
        let (marker, color) = self.link.marker();
        canvas.put(
            x + 1,
            y,
            &format!(" {marker} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        );
        let badge = if self.external { "[ext] " } else { "" };
        let name = clip(&self.name, width - 5 - badge.len() - 1);
        let mut style = Style::default()
            .fg(theme::TEXT)
            .add_modifier(Modifier::BOLD);
        if self.related {
            style = style.fg(theme::ACCENT).add_modifier(Modifier::UNDERLINED);
        }
        canvas.put(x + 4, y, &name, style);
        let after = x + 4 + name.width();
        canvas.put(
            after,
            y,
            &format!(" {badge}"),
            Style::default().fg(theme::WARN),
        );
        for (index, (text, color)) in self.lines.iter().enumerate() {
            canvas.put(
                x + 2,
                y + 1 + index,
                &clip(text, width - 3),
                Style::default().fg(*color),
            );
        }
    }
}

fn status<'a>(app: &'a TuiApp, name: &str) -> Option<&'a InterfaceStatusView> {
    app.dashboard
        .interfaces
        .iter()
        .find(|status| status.interface.name == name)
}

fn config<'a>(app: &'a TuiApp, name: &str) -> Option<&'a InterfaceConfigView> {
    app.dashboard
        .inventory
        .as_deref()
        .unwrap_or(&app.router.saved_interfaces)
        .iter()
        .find(|entry| entry.name == name)?
        .configured
        .as_ref()
}

/// Prefer the main table, where ordinary uplinks install their default route.
fn default_route<'a>(app: &'a TuiApp, name: &str) -> Option<&'a RouteStatusView> {
    app.router
        .routes
        .iter()
        .filter(|route| {
            route.destination.prefix_len() == 0 && route.output_interface.as_deref() == Some(name)
        })
        .min_by_key(|route| (route.table != 254, route.metric.unwrap_or(0)))
}

fn node(app: &TuiApp, name: &str, related: &str) -> Node {
    let status = status(app, name);
    let config = config(app, name);
    let link = Link::of(app, name);
    let mut lines = Vec::new();
    if let Link::Broken(reason) = link {
        let text = match reason {
            "no link" => "No link: check the cable".into(),
            reason => format!("Device {reason}"),
        };
        lines.push((text, theme::BAD));
    }
    let observed = status.and_then(|status| status.ipv4_addresses.first());
    match (observed, config.and_then(|config| config.ipv4)) {
        (Some(address), _) => {
            let more = status.map_or(0, |status| status.ipv4_addresses.len()) - 1;
            let more = if more > 0 {
                format!(" +{more}")
            } else {
                String::new()
            };
            lines.push((
                format!("{}/{}{more}", address.address, address.prefix_len),
                theme::TEXT,
            ));
        }
        (None, Some(address)) => lines.push((format!("{address} (saved)"), theme::WARN)),
        (None, None) => lines.push(("No IPv4 address".into(), theme::MUTED)),
    }
    if let Some(config) = config {
        if let Some(wifi) = &config.wifi {
            lines.push((format!("Wi-Fi AP: {}", wifi.ssid), theme::MUTED));
        } else if config.wifi_client.is_some() {
            lines.push(("Wi-Fi client".into(), theme::MUTED));
        }
        if config.dhcp.is_some() {
            let leases = app
                .router
                .lease_counts
                .iter()
                .find(|(interface, _)| interface == name)
                .map_or(String::new(), |(_, count)| {
                    format!(" · {count} lease{}", if *count == 1 { "" } else { "s" })
                });
            lines.push((format!("DHCP server{leases}"), theme::MUTED));
        }
    }
    if let Some(history) = status.and_then(|s| app.dashboard_ui.traffic.get(&s.interface.index)) {
        let rate = crate::tui::dashboard::format_rate;
        lines.push((
            format!(
                "↓{} ↑{}",
                rate(history.current_rx_rate),
                rate(history.current_tx_rate)
            ),
            theme::ACCENT,
        ));
    }
    Node {
        name: name.into(),
        link,
        external: !config.is_some_and(|config| config.managed) && !is_hop(app, name),
        related: related == name,
        lines,
    }
}

fn is_hop(app: &TuiApp, name: &str) -> bool {
    hop_profile(app, name).is_some()
}

fn hop_profile<'a>(app: &'a TuiApp, name: &str) -> Option<&'a str> {
    app.router
        .proposed_router_config
        .vpn_chain
        .iter()
        .enumerate()
        .find(|(index, _)| hop_interface_name(*index as u32) == name)
        .map(|(_, hop)| hop.profile_name.as_str())
}

fn exit_node(app: &TuiApp, name: &str, related: &str) -> Node {
    let mut node = node(app, name, related);
    // Keep traffic last; the path details belong next to the address.
    let at = node
        .lines
        .len()
        .min(if matches!(node.link, Link::Broken(_)) {
            2
        } else {
            1
        });
    let gateway = match default_route(app, name) {
        Some(route) => match route.gateway {
            Some(gateway) => (format!("Gateway {gateway}"), theme::TEXT),
            None => ("Default route, on-link".into(), theme::TEXT),
        },
        None => ("No default route".into(), theme::WARN),
    };
    node.lines.insert(at, gateway);
    if let Some(profile) = hop_profile(app, name) {
        node.lines
            .insert(at, (format!("VPN: {profile}"), theme::ACCENT_ALT));
    }
    node
}

fn glyph(bits: u8) -> &'static str {
    match bits {
        b if b == UP | DOWN => "│",
        b if b == LEFT | RIGHT => "─",
        b if b == DOWN | RIGHT => "╭",
        b if b == DOWN | LEFT => "╮",
        b if b == UP | RIGHT => "╰",
        b if b == UP | LEFT => "╯",
        b if b == UP | DOWN | RIGHT => "├",
        b if b == UP | DOWN | LEFT => "┤",
        b if b == DOWN | LEFT | RIGHT => "┬",
        b if b == UP | LEFT | RIGHT => "┴",
        _ => "┼",
    }
}

/// One exit and every local network sharing through it.
fn group(
    app: &TuiApp,
    exit: &str,
    rules: &[&ForwardingConfigView],
    related: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let box_width = ((width - GUTTER - INTERNET.width()) / 2).min(MAX_BOX);
    let right = exit_node(app, exit, related);
    let sources: Vec<_> = rules
        .iter()
        .map(|rule| {
            let mut source = node(app, &rule.from, related);
            if let Some(subnet) = rule.source_subnet {
                source
                    .lines
                    .push((format!("Only {subnet}"), theme::ACCENT_ALT));
            }
            source
        })
        .collect();
    let left_height: usize = sources.iter().map(Node::height).sum();
    let height = left_height.max(right.height());
    let mut canvas = Canvas::new(width, height);

    let right_x = box_width + GUTTER;
    let right_y = (height - right.height()) / 2;
    let target = right_y + right.height() / 2;
    let bus = box_width + BUS;
    let mut y = (height - left_height) / 2;
    let mut wires: HashMap<usize, u8> = HashMap::new();
    let mut connect = |row: usize, side: u8| {
        *wires.entry(row).or_default() |= side;
        let (first, last, at_row, at_target) = if row < target {
            (row, target, DOWN, UP)
        } else if row > target {
            (target, row, UP, DOWN)
        } else {
            return;
        };
        *wires.entry(row).or_default() |= at_row;
        *wires.entry(target).or_default() |= at_target;
        for between in first + 1..last {
            *wires.entry(between).or_default() |= UP | DOWN;
        }
    };
    connect(target, RIGHT);
    let mut any_up = false;
    for (source, rule) in sources.iter().zip(rules) {
        source.draw(&mut canvas, 0, y, box_width);
        let row = y + source.height() / 2;
        y += source.height();
        connect(row, LEFT);
        let broken =
            matches!(source.link, Link::Broken(_)) || matches!(right.link, Link::Broken(_));
        // A staged rule is not in effect, whatever the state of its links.
        let draft = app
            .router
            .saved_router_config
            .as_ref()
            .is_some_and(|saved| !saved.forwarding.as_deref().unwrap_or(&[]).contains(rule));
        let usable = !draft && source.link == Link::Up && right.link == Link::Up;
        any_up |= usable;
        let (label, color) = if draft {
            (" draft ", theme::WARN)
        } else if broken {
            (" down ", theme::BAD)
        } else {
            (
                if rule.masquerade { " NAT " } else { " no NAT " },
                if usable { theme::GOOD } else { theme::WARN },
            )
        };
        let style = Style::default().fg(color);
        canvas.put(box_width - 1, row, "├", style);
        canvas.put(box_width, row, &"─".repeat(BUS), style);
        canvas.put(
            box_width + (BUS - label.len()) / 2,
            row,
            label,
            style.add_modifier(Modifier::BOLD),
        );
    }
    let wire = Style::default().fg(if matches!(right.link, Link::Broken(_)) {
        theme::BAD
    } else if any_up {
        theme::GOOD
    } else {
        theme::WARN
    });
    for (row, bits) in wires {
        canvas.put(bus, row, glyph(bits), wire);
    }
    right.draw(&mut canvas, right_x, right_y, box_width);
    canvas.put(
        bus + 1,
        target,
        &format!("{}▶", "─".repeat(GUTTER - BUS - 2)),
        wire,
    );
    if default_route(app, exit).is_some() && !matches!(right.link, Link::Broken(_)) {
        canvas.put(
            right_x + box_width,
            target,
            INTERNET,
            Style::default().fg(theme::MUTED),
        );
    }
    canvas.into_lines().collect()
}

fn heading(text: &str) -> Line<'static> {
    Line::styled(
        text.to_owned(),
        Style::default()
            .fg(theme::ACCENT)
            .add_modifier(Modifier::BOLD),
    )
}

pub(super) fn lines(app: &TuiApp, width: u16) -> Vec<Line<'static>> {
    let router = &app.router;
    let draft = &router.proposed_router_config;
    let rows = router.route_rows();
    let selected_row = rows.get(router.selected_route);
    let selected = selected_row.and_then(crate::tui::router::row_config);
    let related = selected
        .as_ref()
        .and_then(|route| route.output_interface.clone())
        .unwrap_or_default();
    let mut lines = Vec::new();
    let warning = |text: &str| Line::styled(text.to_owned(), Style::default().fg(theme::WARN));
    if !router.topology.loaded {
        lines.push(warning("Refresh incomplete / no data"));
    }
    if router.staged {
        lines.push(warning("Draft: includes edits that are not applied yet"));
    }

    let rules = draft.forwarding.as_deref().unwrap_or(&[]);
    let forwarding = router
        .plan
        .as_ref()
        .map(|plan| plan.dataplane.snapshot.ipv4_forwarding);
    lines.push(Line::from(vec![
        Span::styled("Router  ", Style::default().fg(theme::MUTED)),
        Span::styled(
            if router.enabled {
                "enabled"
            } else {
                "disabled"
            },
            Style::default().fg(if router.enabled {
                theme::GOOD
            } else {
                theme::MUTED
            }),
        ),
        Span::styled(
            format!(
                " · IPv4 forwarding {} · {} sharing rule{}",
                match forwarding {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "unknown",
                },
                rules.len(),
                if rules.len() == 1 { "" } else { "s" }
            ),
            Style::default().fg(theme::TEXT),
        ),
    ]));
    lines.push(Line::default());

    let mut exits: Vec<&str> = Vec::new();
    for rule in rules {
        if !exits.contains(&rule.to.as_str()) {
            exits.push(&rule.to);
        }
    }
    for exit in exits {
        let rules: Vec<_> = rules.iter().filter(|rule| rule.to == exit).collect();
        lines.extend(group(app, exit, &rules, &related, usize::from(width)));
        lines.push(Line::default());
    }
    if rules.is_empty() {
        lines.push(note(
            "No forwarding connections. Press 2, then a to add one.",
        ));
        lines.push(Line::default());
    }

    let mut isolated: Vec<_> = app
        .dashboard
        .inventory
        .as_deref()
        .unwrap_or(&router.saved_interfaces)
        .iter()
        .filter(|entry| {
            entry
                .configured
                .as_ref()
                .is_some_and(|config| config.role == InterfaceRole::Output)
                && !rules.iter().any(|rule| rule.from == entry.name)
        })
        .map(|entry| entry.name.as_str())
        .collect();
    isolated.sort_unstable();
    if !isolated.is_empty() {
        lines.push(heading("Local networks without Internet sharing"));
        for name in isolated {
            let node = node(app, name, &related);
            let (marker, color) = node.link.marker();
            lines.push(Line::from(vec![
                Span::styled(format!("  {marker} "), Style::default().fg(color)),
                Span::styled(format!("{name}  "), Style::default().fg(theme::TEXT)),
                Span::styled(
                    node.lines
                        .iter()
                        .map(|(text, _)| text.as_str())
                        .collect::<Vec<_>>()
                        .join(" · "),
                    Style::default().fg(theme::MUTED),
                ),
            ]));
        }
        lines.push(Line::default());
    }

    if !draft.vpn_chain.is_empty() || draft.uplink.is_some() {
        lines.push(heading("Uplink / VPN path"));
        // Saved order starts at the physical uplink; show the outbound order.
        for (index, hop) in draft.vpn_chain.iter().enumerate().rev() {
            let name = hop_interface_name(index as u32);
            let (marker, color) = Link::of(app, &name).marker();
            lines.push(Line::from(vec![
                Span::styled(format!("  {marker} "), Style::default().fg(color)),
                Span::raw(format!("VPN: {name}")),
                Span::styled(
                    format!("  Profile: {}", hop.profile_name),
                    Style::default().fg(theme::ACCENT_ALT),
                ),
            ]));
            lines.push(note("  ↓ carried inside"));
        }
        match &draft.uplink {
            Some(uplink) => {
                let (marker, color) = Link::of(app, &uplink.interface).marker();
                let gateway = default_route(app, &uplink.interface)
                    .and_then(|route| route.gateway)
                    .map_or(String::new(), |gateway| format!("  Gateway {gateway}"));
                lines.push(Line::from(vec![
                    Span::styled(format!("  {marker} "), Style::default().fg(color)),
                    Span::raw(format!("Uplink: {}{gateway}", uplink.interface)),
                ]));
            }
            None => lines.push(warning("  ? Uplink: not configured")),
        }
        lines.push(Line::default());
    }

    if !draft.port_forwards.is_empty() {
        lines.push(heading("Incoming port forwards"));
        for rule in &draft.port_forwards {
            let down = [&rule.from, &rule.to]
                .into_iter()
                .any(|name| matches!(Link::of(app, name), Link::Broken(_)));
            lines.push(Line::styled(
                format!(
                    "  {} :{}/{} ─▶ {} {}:{}{}",
                    rule.from,
                    rule.external_port,
                    format!("{:?}", rule.protocol).to_lowercase(),
                    rule.to,
                    rule.target_address,
                    rule.target_port,
                    if down { "  (interface down)" } else { "" }
                ),
                Style::default().fg(if down { theme::BAD } else { theme::TEXT }),
            ));
        }
        lines.push(Line::default());
    }

    lines.push(heading("Selected route (route list)"));
    lines.push(match (&selected, selected_row) {
        (Some(route), Some(row)) => note(format!(
            "  {} {} dev {} · table {} · metric {} · {}",
            route.destination,
            route
                .gateway
                .map_or("on-link".into(), |gateway| format!("via {gateway}")),
            route.output_interface.as_deref().unwrap_or("unknown"),
            route.table,
            route.metric.unwrap_or(0),
            row.observed.as_ref().map_or_else(
                || "saved / not observed".into(),
                |route| route.owner.to_string()
            ),
        )),
        _ => note("  No route selected"),
    });
    lines
}
