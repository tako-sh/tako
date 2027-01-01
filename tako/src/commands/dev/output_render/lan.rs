use super::shared::{RESET, ansi_rgb, muted, split_route_pattern};

/// Convert a `.test` / `.tako.test` route to its `.local` LAN equivalent.
pub(in crate::commands::dev) fn to_local_route(route: &str) -> Option<String> {
    let (host, path) = split_route_pattern(route);
    let (wildcard, host) = if let Some(rest) = host.strip_prefix("*.") {
        ("*.", rest)
    } else {
        ("", host)
    };
    let base = host
        .strip_suffix(".tako.test")
        .or_else(|| host.strip_suffix(".test"))?;
    Some(match path {
        Some(path) => format!("{wildcard}{base}.local{path}"),
        None => format!("{wildcard}{base}.local"),
    })
}

/// Render a LAN mode block: routes + QR code as a single visual unit.
pub(in crate::commands::dev) fn format_lan_block(hosts: &[String], ca_url: &str) -> Vec<String> {
    let url_color = ansi_rgb(240, 175, 95);
    let warn_color = ansi_rgb(234, 211, 156);
    let mut out = Vec::new();
    out.push(String::new());

    // Wildcard routes cannot be advertised via mDNS (Bonjour/Avahi) — each
    // concrete subdomain needs its own record — so they are excluded from
    // the LAN route list (which would otherwise mislead the user into
    // trying an unreachable URL). Only concrete hostnames are listed.
    let concrete_hosts: Vec<String> = hosts
        .iter()
        .filter(|h| !split_route_pattern(h).0.starts_with("*."))
        .filter_map(|h| to_local_route(h))
        .collect();
    let wildcard_host = hosts
        .iter()
        .map(|h| split_route_pattern(h).0)
        .find(|h| h.starts_with("*.") && to_local_route(h).is_some());

    if concrete_hosts.is_empty() {
        out.push(format!(
            "  {}",
            muted("No routes are reachable on your local network")
        ));
    } else {
        out.push(format!(
            "  {}",
            "Your app is now available on your local network at these routes"
        ));
        out.push(String::new());
        for local in &concrete_hosts {
            out.push(format!("  {url_color}https://{local}{RESET}"));
        }
    }

    // If there are any wildcard routes, explain why they were excluded and
    // suggest a concrete example derived from one of them. `!` is flush-left
    // so the body text column lines up with the URL text column above.
    if let Some(wildcard_host) = wildcard_host {
        let example = wildcard_host.replacen('*', "tenant", 1);
        out.push(String::new());
        out.push(format!(
            "{warn_color}! Wildcard routes can't be advertised to devices via mDNS{RESET}"
        ));
        out.push(format!(
            "  {warn_color}Use non-wildcard routes (e.g. {example}) to reach it from your phone{RESET}"
        ));
    }

    out.push(String::new());
    match minato::certificate_qr(ca_url) {
        Ok(qr) => out.extend(qr.lines().map(|line| format!("  {line}"))),
        Err(_) => out.push(format!("  {ca_url}")),
    }
    out.push(format!(
        "  {}",
        "Scan to install the CA certificate on your device"
    ));
    out.push(format!(
        "  {}",
        muted(
            "If the page doesn't load, your Wi-Fi may use client isolation and LAN mode won't work"
        )
    ));
    out.push(String::new());
    out
}
