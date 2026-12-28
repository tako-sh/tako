//! Route pattern parsing, validation and matching shared by the CLI, server
//! and local dev proxy.
//!
//! A route is a hostname, exact (`api.example.com`) or wildcard
//! (`*.example.com`), with an optional path: exact (`/api`), a subtree
//! (`/api/*`) or a prefix (`/api*`). Hostnames compare without case, as
//! requests match them; paths compare exactly after trailing-slash
//! normalization.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    Empty,
    PathOnly,
    InvalidHost(String),
    InvalidWildcard(String),
    InvalidPath(String),
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Route pattern cannot be empty"),
            Self::PathOnly => f.write_str("Route pattern must include a hostname"),
            Self::InvalidHost(reason) => write!(f, "Invalid hostname in route: {reason}"),
            Self::InvalidWildcard(reason) => write!(f, "Invalid wildcard in route: {reason}"),
            Self::InvalidPath(reason) => write!(f, "Invalid path in route: {reason}"),
        }
    }
}

impl std::error::Error for RouteError {}

/// A validated route split into its host pattern and optional path pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutePattern<'a> {
    host: &'a str,
    path: Option<&'a str>,
}

impl<'a> RoutePattern<'a> {
    pub fn parse(route: &'a str) -> Result<Self, RouteError> {
        if route.is_empty() {
            return Err(RouteError::Empty);
        }
        if route.starts_with('/') {
            return Err(RouteError::PathOnly);
        }
        let (host, path) = split_route(route);
        validate_host_pattern(host)?;
        if let Some(path) = path {
            validate_path_pattern(path)?;
        }
        Ok(Self { host, path })
    }

    pub fn host(&self) -> &'a str {
        self.host
    }

    pub fn path(&self) -> Option<&'a str> {
        self.path
    }

    pub fn host_is_wildcard(&self) -> bool {
        self.host.starts_with("*.")
    }

    pub fn matches(&self, hostname: &str, path: &str) -> bool {
        hostname_matches(self.host, hostname)
            && self
                .path
                .is_none_or(|pattern_path| path_matches(pattern_path, path))
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        if !host_patterns_overlap(self.host, other.host) {
            return false;
        }
        match (self.path, other.path) {
            (Some(a), Some(b)) => path_patterns_overlap(a, b),
            // A route without a path takes every path of its hosts.
            _ => true,
        }
    }

    /// Ranking used to choose the most specific route. Higher is more
    /// specific: exact hosts beat wildcard hosts, longer path prefixes beat
    /// shorter ones, and an exact path beats a wildcard of equal length.
    pub fn specificity(&self) -> (u8, usize, u8) {
        let host_score: u8 = if self.host_is_wildcard() { 1 } else { 2 };
        let (path_len, exact_bonus) = match self.path {
            None => (0, 0),
            Some(path) => {
                if let Some(prefix) = path.strip_suffix("/*") {
                    (prefix.len(), 0)
                } else if let Some(prefix) = path.strip_suffix('*') {
                    (prefix.len(), 0)
                } else {
                    (normalize_exact_path(path).len(), 1)
                }
            }
        };
        (host_score, path_len, exact_bonus)
    }
}

/// Parse and validate a route pattern.
pub fn parse_route(route: &str) -> Result<RoutePattern<'_>, RouteError> {
    RoutePattern::parse(route)
}

/// Validate a route pattern without retaining it.
pub fn validate_route(route: &str) -> Result<(), RouteError> {
    parse_route(route).map(|_| ())
}

/// Splits a route into its hostname and optional path. Callers that need to
/// reject invalid patterns must use [`parse_route`].
pub fn split_route(route: &str) -> (&str, Option<&str>) {
    match route.find('/') {
        Some(idx) => (&route[..idx], Some(&route[idx..])),
        None => (route, None),
    }
}

fn validate_host_pattern(host: &str) -> Result<(), RouteError> {
    if host.is_empty() {
        return Err(RouteError::InvalidHost("hostname is empty".into()));
    }
    let hostname = if let Some(suffix) = host.strip_prefix("*.") {
        if suffix.is_empty() || suffix.contains('*') {
            return Err(RouteError::InvalidWildcard(
                "hostname wildcard must be a single leading '*.'".into(),
            ));
        }
        suffix
    } else {
        if host.contains('*') {
            return Err(RouteError::InvalidWildcard(
                "wildcard in hostname must be at the start (e.g., *.example.com)".into(),
            ));
        }
        host
    };
    // Reserve the private broker alias and the local development hostname.
    // Public domains with a "broker" subdomain are unrelated.
    if hostname.eq_ignore_ascii_case("broker")
        || hostname.eq_ignore_ascii_case("broker.test")
        || hostname.split_once('.').is_some_and(|(label, rest)| {
            (rest.eq_ignore_ascii_case("tako") && label.to_ascii_lowercase().starts_with("broker-"))
                || label.eq_ignore_ascii_case("broker")
                    && rest
                        .rsplit('.')
                        .next()
                        .is_some_and(|tld| tld.eq_ignore_ascii_case("tako"))
        })
    {
        return Err(RouteError::InvalidHost("broker is reserved by Tako".into()));
    }
    if hostname.is_empty() || hostname.len() > 253 {
        return Err(RouteError::InvalidHost(host.to_string()));
    }
    for label in hostname.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(RouteError::InvalidHost(host.to_string()));
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return Err(RouteError::InvalidHost(host.to_string()));
        }
        if !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return Err(RouteError::InvalidHost(host.to_string()));
        }
    }
    Ok(())
}

fn validate_path_pattern(path: &str) -> Result<(), RouteError> {
    if !path.starts_with('/') {
        return Err(RouteError::InvalidPath("path must start with '/'".into()));
    }
    if let Some(index) = path.find('*') {
        if index + 1 != path.len() || path[..index].contains('*') {
            return Err(RouteError::InvalidWildcard(
                "wildcard in path must be a trailing '*' (e.g., /api/* or /api*)".into(),
            ));
        }
    }
    if path.bytes().any(|byte| {
        byte <= b' ' || byte >= 0x7f || matches!(byte, b'?' | b'#' | b'\\' | b'"' | b'<' | b'>')
    }) {
        return Err(RouteError::InvalidPath(path.to_string()));
    }
    Ok(())
}

/// Whether a request for `hostname` and `path` matches `pattern`.
pub fn route_matches(pattern: &str, hostname: &str, path: &str) -> bool {
    parse_route(pattern).is_ok_and(|pattern| pattern.matches(hostname, path))
}

/// Whether some request could match both route patterns.
pub fn routes_overlap(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (parse_route(a), parse_route(b)) else {
        return false;
    };
    a.overlaps(&b)
}

/// Whether two route strings name the same pattern. Hostnames compare without
/// case; paths compare exactly.
pub fn same_route(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (parse_route(a), parse_route(b)) else {
        return false;
    };
    a.host().eq_ignore_ascii_case(b.host()) && a.path() == b.path()
}

/// Hostname-only match used by routing and validation callers.
pub fn hostname_matches(pattern: &str, hostname: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(suffix) => under_wildcard(suffix, hostname),
        None => pattern.eq_ignore_ascii_case(hostname),
    }
}

/// Path-only matching with trailing-slash normalization for exact paths.
pub fn path_matches(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("/*") {
        path.starts_with(prefix)
            && (path.len() == prefix.len() || path[prefix.len()..].starts_with('/'))
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        path.starts_with(prefix)
    } else {
        normalize_exact_path(pattern) == normalize_exact_path(path)
    }
}

/// Specificity tuple for a route pattern; invalid or empty patterns rank last.
pub fn route_specificity(pattern: &str) -> (u8, usize, u8) {
    parse_route(pattern).map_or((0, 0, 0), |parsed| parsed.specificity())
}

/// Whether `host` is a subdomain of `suffix`: `*.example.com` takes
/// `api.example.com` but not `example.com`.
fn under_wildcard(suffix: &str, host: &str) -> bool {
    host.len() > suffix.len() + 1
        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
        && host[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn host_patterns_overlap(a: &str, b: &str) -> bool {
    match (a.strip_prefix("*."), b.strip_prefix("*.")) {
        (None, None) => a.eq_ignore_ascii_case(b),
        (Some(suffix), None) => under_wildcard(suffix, b),
        (None, Some(suffix)) => under_wildcard(suffix, a),
        (Some(a), Some(b)) => {
            a.eq_ignore_ascii_case(b) || under_wildcard(b, a) || under_wildcard(a, b)
        }
    }
}

fn normalize_exact_path(path: &str) -> &str {
    if path == "/" {
        return "/";
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() { "/" } else { trimmed }
}

/// Representative requests from each side are enough: every pattern kind
/// matches its own representatives, and a subtree or prefix pattern that
/// overlaps another contains one of the other's representatives.
fn path_patterns_overlap(a: &str, b: &str) -> bool {
    representative_paths(a)
        .iter()
        .any(|candidate| path_matches(b, candidate))
        || representative_paths(b)
            .iter()
            .any(|candidate| path_matches(a, candidate))
}

fn representative_paths(pattern: &str) -> Vec<String> {
    if let Some(prefix) = pattern.strip_suffix("/*") {
        let child = if prefix == "/" {
            "/x".to_string()
        } else {
            format!("{prefix}/x")
        };
        vec![prefix.to_string(), child]
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        vec![prefix.to_string(), format!("{prefix}x")]
    } else {
        vec![pattern.to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_match_hosts_without_case_and_paths_exactly() {
        assert!(route_matches("api.example.com", "API.Example.com", "/"));
        assert!(!route_matches("api.example.com", "www.example.com", "/"));
        assert!(route_matches("*.example.com", "Shop.EXAMPLE.com", "/"));
        assert!(!route_matches("*.example.com", "example.com", "/"));
        assert!(route_matches("example.com/api/*", "example.com", "/api/v1"));
        assert!(route_matches("example.com/api/*", "example.com", "/api"));
        assert!(!route_matches("example.com/api/*", "example.com", "/apix"));
        assert!(route_matches("example.com/api*", "example.com", "/apix"));
        assert!(!route_matches("example.com/API", "example.com", "/api"));
        assert!(route_matches("example.com/api", "example.com", "/api/"));
    }

    #[test]
    fn overlapping_routes_share_a_request() {
        assert!(routes_overlap("api.example.com", "API.EXAMPLE.COM"));
        assert!(!routes_overlap("api.example.com", "www.example.com"));
        assert!(routes_overlap("*.example.com", "shop.example.com"));
        assert!(routes_overlap("*.EXAMPLE.com", "shop.example.com"));
        assert!(!routes_overlap("*.example.com", "example.com"));
        assert!(routes_overlap("*.example.com", "*.api.example.com"));
        assert!(!routes_overlap("*.example.com", "*.example.org"));
        assert!(routes_overlap("shop.example.com", "shop.example.com/api/*"));
        assert!(routes_overlap("example.com/api/*", "example.com/api/v1/*"));
        assert!(!routes_overlap("example.com/api/*", "example.com/admin/*"));
        assert!(routes_overlap("example.com/api", "example.com/api/"));
        assert!(!routes_overlap("example.com/api", "example.com/API"));
    }

    #[test]
    fn parser_validates_host_and_wildcard_syntax() {
        for valid in [
            "api.example.com",
            "*.example.com",
            "example.com/api",
            "example.com/api/*",
            "example.com/api*",
            "*.example.com/admin/*",
            "localhost",
            "broker.example.com",
            "broker-api.production.tako",
            "broker.example.test",
            "broker-api.test",
            "example.com/",
            "example.com/*",
        ] {
            assert!(validate_route(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "/api/*",
            "broker",
            "broker.test",
            "BROKER.TAKO/api",
            "broker.production.tako",
            "BrOkEr-foo.tako",
            "api*.example.com",
            "*.foo*.example.com",
            "*.*.example.com",
            "..",
            "../evil.example.com",
            "api.example.com/api/*/x",
            "api.example.com/*/x",
            "api.example.com/api**",
            "api@example.com",
            "api example.com",
            "api.example.com/a b",
            "api.example.com/a?b",
        ] {
            assert!(validate_route(invalid).is_err(), "{invalid}");
        }
        let parsed = parse_route("*.Example.com/api/*").unwrap();
        assert_eq!(parsed.host(), "*.Example.com");
        assert_eq!(parsed.path(), Some("/api/*"));
        assert_eq!(parsed.specificity(), (1, 4, 0));
        assert_eq!(route_specificity("example.com/api"), (2, 4, 1));
        assert_eq!(route_specificity("example.com/api*"), (2, 4, 0));
        assert_eq!(route_specificity("example.com/api/*"), (2, 4, 0));
        assert_eq!(route_specificity("*.example.com"), (1, 0, 0));
    }

    #[test]
    fn same_route_normalizes_host_case_only() {
        assert!(same_route("Example.COM/Api", "example.com/Api"));
        assert!(!same_route("example.com/Api", "example.com/api"));
        assert!(!same_route("example.com/api", "example.com/api/"));
        assert!(!same_route("invalid*", "invalid*"));
    }
}
