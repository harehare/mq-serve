//! Protection against requests that originate from web pages other than our own
//! (DNS rebinding, cross-site requests) and against registering paths from
//! anything but the local CLI.

use std::{io::Write, net::IpAddr, path::PathBuf, sync::Arc};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::handlers::AppState;

/// Header carrying the per-server secret required by /api/add and /api/remove.
pub const TOKEN_HEADER: &str = "x-mq-serve-token";

/// Host names (without port) this server answers to.
pub struct HostPolicy {
    names: Vec<String>,
    /// Set for non-loopback binds, where clients connect by an arbitrary address.
    any_ip: bool,
}

impl HostPolicy {
    pub fn new(bind: &str, allowed_hosts: &[String]) -> Self {
        let bind = strip_brackets(bind).to_ascii_lowercase();
        let loopback =
            bind == "localhost" || bind.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        let mut names = vec!["localhost".to_string(), bind];
        names.extend(
            allowed_hosts
                .iter()
                .map(|h| strip_brackets(h).to_ascii_lowercase()),
        );
        Self {
            names,
            any_ip: !loopback,
        }
    }

    fn allows(&self, host: &str) -> bool {
        let host = strip_brackets(host).to_ascii_lowercase();
        // A DNS rebinding attack needs a domain name under the attacker's
        // control, so address literals are safe to accept.
        match host.parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() || self.any_ip => true,
            _ => self.names.contains(&host),
        }
    }

    /// `Host` must be on the allowlist, and `Origin`, which browsers send on
    /// cross-origin, POST and WebSocket requests, must match `Host`.
    fn check(&self, headers: &HeaderMap) -> bool {
        let Some(host) = single(headers, header::HOST).and_then(parse_authority) else {
            return false;
        };
        if !self.allows(host.host()) {
            return false;
        }
        if !headers.contains_key(header::ORIGIN) {
            return true;
        }
        single(headers, header::ORIGIN)
            .and_then(|o| {
                o.strip_prefix("http://")
                    .or_else(|| o.strip_prefix("https://"))
            })
            .and_then(parse_authority)
            .is_some_and(|origin| origin.as_str().eq_ignore_ascii_case(host.as_str()))
    }
}

fn strip_brackets(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

/// The value of a header that occurs exactly once.
fn single(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn parse_authority(value: &str) -> Option<Authority> {
    if value.contains('@') {
        return None;
    }
    value.parse().ok()
}

/// Middleware applied to every route.
pub async fn guard_origin(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if !state.host_policy.check(request.headers()) {
        return (StatusCode::FORBIDDEN, "forbidden host or origin").into_response();
    }
    next.run(request).await
}

/// Middleware for the routes that change which files are served.
pub async fn require_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let given = request.headers().get(TOKEN_HEADER);
    if given.is_none_or(|t| t.as_bytes() != state.token.as_bytes()) {
        return (StatusCode::UNAUTHORIZED, "missing or invalid token").into_response();
    }
    next.run(request).await
}

pub fn token_file_path(port: u16) -> PathBuf {
    std::env::temp_dir().join(format!("mq-serve-{}.token", port))
}

pub fn generate_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Stores the token where only the current user can read it.
pub fn write_token_file(port: u16, token: &str) -> std::io::Result<()> {
    let path = token_file_path(port);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    // create_new refuses to follow a file or symlink planted in a shared temp dir.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(token.as_bytes())
}

pub fn read_token_file(port: u16) -> Option<String> {
    std::fs::read_to_string(token_file_path(port)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn check(policy: &HostPolicy, host: &str, origin: Option<&str>) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        policy.check(&headers)
    }

    #[test]
    fn loopback_bind_accepts_only_local_hosts() {
        let policy = HostPolicy::new("127.0.0.1", &[]);
        for host in [
            "localhost:7700",
            "LOCALHOST:7700",
            "127.0.0.1:7700",
            "[::1]:7700",
        ] {
            assert!(check(&policy, host, None), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:7700",
            "localhost.evil.example",
            "evil@localhost",
            "192.168.1.10:7700",
            "",
        ] {
            assert!(!check(&policy, host, None), "{host}");
        }
        assert!(!policy.check(&HeaderMap::new()));
    }

    #[test]
    fn origin_must_match_host() {
        let policy = HostPolicy::new("127.0.0.1", &[]);
        let host = "localhost:7700";
        assert!(check(&policy, host, Some("http://localhost:7700")));
        for origin in [
            "http://evil.example",
            "http://localhost:3000",
            "http://127.0.0.1:7700",
            "null",
        ] {
            assert!(!check(&policy, host, Some(origin)), "{origin}");
        }
    }

    #[test]
    fn remote_bind_accepts_addresses_and_listed_names() {
        let policy = HostPolicy::new("0.0.0.0", &["docs.internal".to_string()]);
        assert!(check(&policy, "192.168.1.10:7700", None));
        assert!(check(&policy, "docs.internal:7700", None));
        assert!(!check(&policy, "evil.example:7700", None));
    }
}
