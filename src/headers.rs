use http::{HeaderMap, HeaderName, HeaderValue};
use std::collections::HashMap;
use std::net::IpAddr;

/// Headers that are connection-specific (RFC 7230 §6.1) and MUST be stripped
/// before forwarding. We also consult the request's own `Connection` header
/// for any additional names to remove.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

pub fn strip_hop_by_hop(headers: &mut HeaderMap) {
    // First: collect extra names listed in the inbound Connection header.
    let extras: Vec<HeaderName> = headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .filter_map(|s| HeaderName::from_bytes(s.trim().as_bytes()).ok())
        .collect();
    for name in HOP_BY_HOP {
        headers.remove(*name);
    }
    for name in extras {
        headers.remove(name);
    }
}

pub fn inject_x_forwarded(headers: &mut HeaderMap, client_ip: IpAddr, original_host: &str) {
    let ip_str = client_ip.to_string();
    let new_xff = match headers.get("x-forwarded-for") {
        Some(existing) => existing
            .to_str()
            .map(|s| format!("{s}, {ip_str}"))
            .unwrap_or(ip_str.clone()),
        None => ip_str,
    };
    if let Ok(v) = HeaderValue::from_str(&new_xff) {
        headers.insert("x-forwarded-for", v);
    }
    if let Ok(v) = HeaderValue::from_str(original_host) {
        headers.insert("x-forwarded-host", v);
    }
    headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
}

pub fn apply_inject(headers: &mut HeaderMap, injects: &HashMap<String, String>) {
    for (k, v) in injects {
        let Ok(name) = HeaderName::from_bytes(k.as_bytes()) else { continue };
        let Ok(value) = HeaderValue::from_str(v) else { continue };
        headers.insert(name, value);
    }
}

/// Rewrite a `Location` header so browser-visible redirects point back through
/// the proxy instead of leaking the upstream hostname.
///
/// Rules:
/// - Absolute URL matching the upstream origin (`<scheme>://<host>:<port>`):
///   replace with `<public_scheme>://<public_host>[/<service>]<path>`.
/// - Absolute URL pointing at a different host: leave alone (might be an
///   intentional external redirect — login SSO, etc.).
/// - Path-only Location (`/foo`): if `strip_prefix` is true the backend
///   assumes its own root, but in the browser the request URL is
///   `<public>/<service>/...` so a browser-side resolution of `/foo` would
///   land at `<public>/foo` and bypass the rule. Prepend `/<service>`.
/// - Relative path (does not start with `/`): browser resolves against the
///   request URL, which is already proxy-scoped. Leave alone.
pub fn rewrite_location(
    location: &HeaderValue,
    rule_target: &str,
    rule_strip_prefix: bool,
    service_name: &str,
    public_host: &str,
    public_scheme: &str,
) -> Option<HeaderValue> {
    let loc_str = location.to_str().ok()?;

    if let Ok(loc_url) = reqwest::Url::parse(loc_str) {
        let target_url = reqwest::Url::parse(rule_target).ok()?;
        let same_origin = loc_url.scheme() == target_url.scheme()
            && loc_url.host() == target_url.host()
            && loc_url.port_or_known_default() == target_url.port_or_known_default();
        if !same_origin {
            return None;
        }
        let mut suffix = loc_url.path().to_string();
        if let Some(q) = loc_url.query() {
            suffix.push('?');
            suffix.push_str(q);
        }
        if let Some(f) = loc_url.fragment() {
            suffix.push('#');
            suffix.push_str(f);
        }
        let new_path = if rule_strip_prefix {
            format!("/{service_name}{suffix}")
        } else {
            suffix
        };
        return HeaderValue::from_str(&format!("{public_scheme}://{public_host}{new_path}")).ok();
    }

    if loc_str.starts_with('/') && rule_strip_prefix {
        return HeaderValue::from_str(&format!("/{service_name}{loc_str}")).ok();
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hv(s: &str) -> HeaderValue { HeaderValue::from_str(s).unwrap() }

    #[test]
    fn strips_standard_hop_by_hop() {
        let mut h = HeaderMap::new();
        h.insert("connection", hv("close"));
        h.insert("keep-alive", hv("timeout=5"));
        h.insert("transfer-encoding", hv("chunked"));
        h.insert("authorization", hv("Bearer x"));
        strip_hop_by_hop(&mut h);
        assert!(!h.contains_key("connection"));
        assert!(!h.contains_key("keep-alive"));
        assert!(!h.contains_key("transfer-encoding"));
        assert_eq!(h.get("authorization").unwrap(), "Bearer x");
    }

    #[test]
    fn strips_names_listed_in_connection_header() {
        let mut h = HeaderMap::new();
        h.insert("connection", hv("close, x-custom-hop"));
        h.insert("x-custom-hop", hv("val"));
        h.insert("x-keep-me", hv("val"));
        strip_hop_by_hop(&mut h);
        assert!(!h.contains_key("x-custom-hop"));
        assert!(h.contains_key("x-keep-me"));
    }

    #[test]
    fn xff_appends_when_present() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", hv("10.0.0.1"));
        inject_x_forwarded(&mut h, "10.0.0.2".parse().unwrap(), "localhost:8888");
        assert_eq!(h.get("x-forwarded-for").unwrap(), "10.0.0.1, 10.0.0.2");
        assert_eq!(h.get("x-forwarded-host").unwrap(), "localhost:8888");
        assert_eq!(h.get("x-forwarded-proto").unwrap(), "http");
    }

    #[test]
    fn xff_creates_when_absent() {
        let mut h = HeaderMap::new();
        inject_x_forwarded(&mut h, "10.0.0.3".parse().unwrap(), "localhost:8888");
        assert_eq!(h.get("x-forwarded-for").unwrap(), "10.0.0.3");
    }

    #[test]
    fn inject_overrides_existing() {
        let mut h = HeaderMap::new();
        h.insert("authorization", hv("Bearer client"));
        let mut injects = HashMap::new();
        injects.insert("Authorization".into(), "Bearer proxy".into());
        apply_inject(&mut h, &injects);
        assert_eq!(h.get("authorization").unwrap(), "Bearer proxy");
    }

    #[test]
    fn rewrite_absolute_upstream_location() {
        let out = rewrite_location(
            &hv("https://order.prod.lan:8443/login?next=/dashboard"),
            "https://order.prod.lan:8443",
            true,
            "order-svc",
            "localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(
            out.to_str().unwrap(),
            "http://localhost:8888/order-svc/login?next=/dashboard"
        );
    }

    #[test]
    fn rewrite_preserves_fragment() {
        let out = rewrite_location(
            &hv("https://order.prod.lan:8443/page#section"),
            "https://order.prod.lan:8443",
            true,
            "order-svc",
            "localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(
            out.to_str().unwrap(),
            "http://localhost:8888/order-svc/page#section"
        );
    }

    #[test]
    fn rewrite_no_strip_prefix_keeps_path() {
        let out = rewrite_location(
            &hv("https://api.lan/v1/x"),
            "https://api.lan",
            false,
            "api",
            "localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "http://localhost:8888/v1/x");
    }

    #[test]
    fn rewrite_path_only_location_adds_service_prefix() {
        let out = rewrite_location(
            &hv("/dashboard"),
            "https://order.prod.lan:8443",
            true,
            "order-svc",
            "localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "/order-svc/dashboard");
    }

    #[test]
    fn rewrite_relative_location_left_alone() {
        // Browser resolves "dashboard" against /order-svc/login → /order-svc/dashboard
        let out = rewrite_location(
            &hv("dashboard"),
            "https://order.prod.lan:8443",
            true,
            "order-svc",
            "localhost:8888",
            "http",
        );
        assert!(out.is_none());
    }

    #[test]
    fn rewrite_external_redirect_left_alone() {
        // SSO/login flows often redirect to a third-party IdP — don't proxy that.
        let out = rewrite_location(
            &hv("https://accounts.google.com/oauth/authorize?..."),
            "https://order.prod.lan:8443",
            true,
            "order-svc",
            "localhost:8888",
            "http",
        );
        assert!(out.is_none());
    }

    #[test]
    fn rewrite_handles_default_ports() {
        // Target uses default https port (implicit 443); Location includes :443 explicitly.
        let out = rewrite_location(
            &hv("https://order.prod.lan:443/login"),
            "https://order.prod.lan",
            true,
            "order-svc",
            "localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "http://localhost:8888/order-svc/login");
    }
}
