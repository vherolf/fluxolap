//! Refuses requests that a web page makes behind its visitor's back. fluxolap has no login: whoever reaches the port
//! may do everything, and a browser reaches `127.0.0.1` and the local network for every page it shows.

use crate::error::ApiError;
use crate::Cors;
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::IpAddr;
use std::sync::Arc;

/// The names in the `Host` header the server answers to. `localhost` and IP addresses are always fine.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Hosts {
    /// Every name: the server can't know the ones a container network or a proxy gives it.
    #[default]
    Any,
    /// These names only (without a port).
    Only(Vec<String>),
}

impl Hosts {
    /// From `FLUXOLAP_ALLOWED_HOSTS`'s format, a comma-separated list. Without it, every name, unless the server
    /// listens on a loopback address (`listen`): nobody calls that one by another name for a good reason.
    pub fn parse(value: &str, listen: &str) -> Self {
        let names: Vec<String> = value.split(',').map(|n| host_name(n.trim()).to_ascii_lowercase()).filter(|n| !n.is_empty()).collect();
        if names.is_empty() && !is_loopback(listen) {
            Hosts::Any
        } else {
            Hosts::Only(names)
        }
    }

    fn allows(&self, host: &str) -> bool {
        let Hosts::Only(names) = self else { return true };
        let name = host_name(host).to_ascii_lowercase();
        let name = name.trim_end_matches('.');
        name == "localhost" || ip(name).is_some() || names.iter().any(|n| n == name)
    }
}

fn is_loopback(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost") || ip(name).is_some_and(|ip| ip.is_loopback())
}

fn ip(name: &str) -> Option<IpAddr> {
    name.trim_start_matches('[').trim_end_matches(']').parse().ok()
}

/// `host[:port]` without the port. An IPv6 address with a port is in brackets.
fn host_name(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) && (name.ends_with(']') || !name.contains(':')) => name,
        _ => host,
    }
}

pub struct Guard {
    pub hosts: Hosts,
    pub cors: Cors,
}

/// - **`Host`**: a page whose DNS name is switched to this server's address is, to the browser, this server's own site
///   and may do everything. Only the name gives it away (DNS rebinding).
/// - **`Origin`**: browsers send it with every request that isn't a plain read of the own site. One that is neither the
///   server's own nor allowed by CORS is refused. CORS alone doesn't do that, it only keeps the page from reading
///   the answer, and a request without a JSON body isn't even asked for first (an import, a save).
///   Clients that aren't browsers don't send it.
pub async fn check(guard: Arc<Guard>, request: Request, next: Next) -> Response {
    match guard.refusal(request.headers(), request.uri().authority().map(|a| a.as_str())) {
        Some(refusal) => refusal.into_response(),
        None => next.run(request).await,
    }
}

impl Guard {
    fn refusal(&self, headers: &HeaderMap, authority: Option<&str>) -> Option<ApiError> {
        let text = |name: header::HeaderName| headers.get(name).map(|v| v.to_str().unwrap_or(""));
        // No Host at all: HTTP/1.0, not a browser.
        let host = text(header::HOST).or(authority);
        if let Some(host) = host.filter(|h| !self.hosts.allows(h)) {
            let detail = format!("the server doesn't answer to the name '{}'; FLUXOLAP_ALLOWED_HOSTS lists the names it does", host_name(host));
            return Some(ApiError::new(StatusCode::FORBIDDEN, "host_not_allowed", detail));
        }
        let origin = text(header::ORIGIN)?;
        let own = origin.split_once("://").is_some_and(|(_, o)| host.is_some_and(|h| h.eq_ignore_ascii_case(o)))
            // Behind a proxy that passes another Host on. Only the browser can set this header.
            || headers.get("sec-fetch-site").is_some_and(|v| v == "same-origin");
        let allowed = match &self.cors {
            Cors::Off => false,
            Cors::Any => true,
            Cors::Origins(list) => list.iter().any(|o| o == origin),
        };
        (!own && !allowed).then(|| {
            let detail = format!("requests from the site '{origin}' are not allowed; FLUXOLAP_CORS_ORIGINS lists the sites that are");
            ApiError::new(StatusCode::FORBIDDEN, "origin_not_allowed", detail)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(guard: &Guard, headers: &[(&'static str, &str)]) -> bool {
        let map = headers.iter().map(|&(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect();
        guard.refusal(&map, None).is_some()
    }

    #[test]
    fn a_loopback_server_answers_to_localhost_addresses_and_listed_names_only() {
        let local = Guard { hosts: Hosts::parse("", "127.0.0.1"), cors: Cors::Off };
        for host in ["localhost", "LOCALHOST:7777", "127.0.0.1:7777", "[::1]:7777", "192.168.1.5"] {
            assert!(!refused(&local, &[("host", host)]), "{host}");
        }
        assert!(refused(&local, &[("host", "evil.example:7777")]));
        assert!(refused(&local, &[("host", "localhost.evil.example")]));
        assert!(!refused(&local, &[]), "HTTP/1.0 without a Host");
        assert_eq!(Hosts::parse("", "::1"), Hosts::Only(vec![]));
        assert_eq!(Hosts::parse("", "0.0.0.0"), Hosts::Any);
        let named = Guard { hosts: Hosts::parse("olap, Olap.example.com:443", "0.0.0.0"), cors: Cors::Off };
        assert!(!refused(&named, &[("host", "olap:7777")]));
        assert!(!refused(&named, &[("host", "olap.example.com")]));
        assert!(refused(&named, &[("host", "evil.example")]));
    }

    #[test]
    fn another_sites_origin_is_refused_the_own_and_the_listed_are_not() {
        let guard = Guard { hosts: Hosts::Any, cors: Cors::parse("http://localhost:8080") };
        let host = ("host", "olap:7777");
        assert!(!refused(&guard, &[host]));
        assert!(!refused(&guard, &[host, ("origin", "http://olap:7777")]));
        assert!(!refused(&guard, &[host, ("origin", "http://localhost:8080")]));
        assert!(!refused(&guard, &[host, ("origin", "https://olap.example.com"), ("sec-fetch-site", "same-origin")]));
        assert!(refused(&guard, &[host, ("origin", "http://evil.example"), ("sec-fetch-site", "cross-site")]));
        assert!(refused(&guard, &[host, ("origin", "null")]));
        assert!(!refused(&Guard { hosts: Hosts::Any, cors: Cors::Any }, &[host, ("origin", "http://evil.example")]));
    }
}
