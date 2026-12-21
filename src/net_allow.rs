//! Fork (N2): when `control.network_allowlist` is set, DeskDive's own
//! connections go only to those hosts. Loopback never leaves the machine, so it
//! is always allowed. HTTP clients here follow no redirects, so checking the
//! host once per client covers every request it makes.
// shortcut: covers DeskDive's own traffic, not the browser or apps it drives;
// use a firewall rule if those need limiting too.
use std::sync::OnceLock;

static HOSTS: OnceLock<Vec<String>> = OnceLock::new();

/// Set once per process, before any client is built. Empty means no limit.
pub fn enable(hosts: &[String]) {
    if !hosts.is_empty() {
        let _ = HOSTS.set(hosts.to_vec());
    }
}

/// True when DeskDive may connect to `host`.
pub fn allowed(host: &str) -> bool {
    HOSTS.get().is_none_or(|hosts| permits(hosts, host))
}

/// Exact host names only: no wildcards, so `evil-api.anthropic.com.example`
/// can never match.
fn permits(hosts: &[String], host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
        || hosts.iter().any(|h| h.trim().eq_ignore_ascii_case(host))
}

#[cfg(test)]
mod tests {
    use super::permits;

    #[test]
    fn only_listed_hosts_and_loopback_pass() {
        let hosts = ["api.anthropic.com".to_owned()];
        for ok in [
            "api.anthropic.com",
            "API.Anthropic.com.",
            "127.0.0.1",
            "[::1]",
            "localhost",
        ] {
            assert!(permits(&hosts, ok), "{ok}");
        }
        for no in [
            "anthropic.com",
            "api.anthropic.com.evil.test",
            "xapi.anthropic.com",
            "10.0.0.1",
        ] {
            assert!(!permits(&hosts, no), "{no}");
        }
    }
}
