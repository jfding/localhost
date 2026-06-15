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

/// Rewrite a `Location` header so browser-visible redirects don't leak the
/// upstream hostname.
///
/// Rules:
/// - Absolute URL matching the upstream origin: replace scheme+host+port with
///   `<public_scheme>://<public_host>`, preserving path/query/fragment.
/// - Absolute URL pointing at a different host (e.g. SSO IdP): leave alone.
/// - Anything else (path-only, relative): leave alone — the browser resolves
///   it against the current request URL, which is already proxy-scoped.
pub fn rewrite_location(
    location: &HeaderValue,
    rule_target: &str,
    public_host: &str,
    public_scheme: &str,
) -> Option<HeaderValue> {
    let loc_str = location.to_str().ok()?;
    let loc_url = reqwest::Url::parse(loc_str).ok()?;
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
    HeaderValue::from_str(&format!("{public_scheme}://{public_host}{suffix}")).ok()
}

/// Rewrite outbound `Origin` and `Referer` so they match the upstream's
/// origin. Used when the upstream runs CSRF middleware that compares
/// Origin/Referer against the request host: without rewriting, the browser's
/// `Origin: http://order.localhost:8888` clashes with the upstream's
/// `Host: order.prod.lan:8443` and CSRF rejects.
///
/// - `Origin` is replaced wholesale with `<scheme>://<host>[:port]` of the
///   upstream target.
/// - `Referer` keeps its path/query/fragment but its scheme+host+port are
///   replaced with the upstream's.
/// - Missing headers are left missing.
pub fn rewrite_origin_referer(headers: &mut HeaderMap, target: &str) {
    let Ok(target_url) = reqwest::Url::parse(target) else { return };
    let Some(host) = target_url.host_str() else { return };
    let mut upstream_origin = format!("{}://{}", target_url.scheme(), host);
    if let Some(port) = target_url.port() {
        upstream_origin.push(':');
        upstream_origin.push_str(&port.to_string());
    }

    if headers.contains_key(http::header::ORIGIN) {
        if let Ok(v) = HeaderValue::from_str(&upstream_origin) {
            headers.insert(http::header::ORIGIN, v);
        }
    }

    if let Some(referer) = headers.get(http::header::REFERER).cloned() {
        if let Ok(referer_str) = referer.to_str() {
            if let Ok(referer_url) = reqwest::Url::parse(referer_str) {
                let mut suffix = referer_url.path().to_string();
                if let Some(q) = referer_url.query() {
                    suffix.push('?');
                    suffix.push_str(q);
                }
                if let Some(f) = referer_url.fragment() {
                    suffix.push('#');
                    suffix.push_str(f);
                }
                if let Ok(v) = HeaderValue::from_str(&format!("{upstream_origin}{suffix}")) {
                    headers.insert(http::header::REFERER, v);
                }
            }
        }
    }
}

/// Rewrite a `Set-Cookie` header so the browser actually stores the cookie
/// against the proxy origin.
///
/// - Drop `Domain=...`: upstream values like `Domain=upstream.lan` don't match
///   the browser-visible host (e.g. `order.localhost`) and would be rejected.
///   With no `Domain`, the cookie defaults to the host that received the
///   response — exactly what we want.
/// - Drop `Secure` when the proxy is plain http: the browser refuses to store
///   `Secure` cookies received over http.
///
/// All other attributes (`Path`, `Expires`, `Max-Age`, `HttpOnly`, `SameSite`)
/// are preserved verbatim.
pub fn rewrite_set_cookie(value: &HeaderValue, public_scheme: &str) -> Option<HeaderValue> {
    let s = value.to_str().ok()?;
    let mut parts = s.split(';');
    let head = parts.next()?; // name=value
    let drop_secure = !public_scheme.eq_ignore_ascii_case("https");
    let mut out = String::with_capacity(s.len());
    out.push_str(head);
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let attr_name = trimmed.split('=').next().unwrap_or("").trim();
        if attr_name.eq_ignore_ascii_case("Domain") {
            continue;
        }
        if drop_secure && attr_name.eq_ignore_ascii_case("Secure") {
            continue;
        }
        out.push_str("; ");
        out.push_str(trimmed);
    }
    HeaderValue::from_str(&out).ok()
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
            "order.localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(
            out.to_str().unwrap(),
            "http://order.localhost:8888/login?next=/dashboard"
        );
    }

    #[test]
    fn rewrite_preserves_fragment() {
        let out = rewrite_location(
            &hv("https://order.prod.lan:8443/page#section"),
            "https://order.prod.lan:8443",
            "order.localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(
            out.to_str().unwrap(),
            "http://order.localhost:8888/page#section"
        );
    }

    #[test]
    fn rewrite_path_only_location_left_alone() {
        // Browser resolves `/dashboard` against the current request URL, which
        // already lives on the proxy host — no rewrite needed.
        let out = rewrite_location(
            &hv("/dashboard"),
            "https://order.prod.lan:8443",
            "order.localhost:8888",
            "http",
        );
        assert!(out.is_none());
    }

    #[test]
    fn rewrite_relative_location_left_alone() {
        let out = rewrite_location(
            &hv("dashboard"),
            "https://order.prod.lan:8443",
            "order.localhost:8888",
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
            "order.localhost:8888",
            "http",
        );
        assert!(out.is_none());
    }

    #[test]
    fn origin_rewritten_to_upstream() {
        let mut h = HeaderMap::new();
        h.insert("origin", hv("http://order.localhost:8888"));
        h.insert("referer", hv("http://order.localhost:8888/cart?step=2"));
        rewrite_origin_referer(&mut h, "https://order.prod.lan:8443");
        assert_eq!(h.get("origin").unwrap(), "https://order.prod.lan:8443");
        assert_eq!(
            h.get("referer").unwrap(),
            "https://order.prod.lan:8443/cart?step=2"
        );
    }

    #[test]
    fn origin_rewrite_drops_default_port() {
        // Upstream URL omits port → Origin omits port too.
        let mut h = HeaderMap::new();
        h.insert("origin", hv("http://order.localhost:8888"));
        rewrite_origin_referer(&mut h, "https://order.prod.lan");
        assert_eq!(h.get("origin").unwrap(), "https://order.prod.lan");
    }

    #[test]
    fn origin_rewrite_skips_absent_headers() {
        let mut h = HeaderMap::new();
        h.insert("x-other", hv("keep"));
        rewrite_origin_referer(&mut h, "https://order.prod.lan:8443");
        assert!(!h.contains_key("origin"));
        assert!(!h.contains_key("referer"));
        assert_eq!(h.get("x-other").unwrap(), "keep");
    }

    #[test]
    fn origin_rewrite_preserves_referer_fragment() {
        let mut h = HeaderMap::new();
        h.insert("referer", hv("http://order.localhost:8888/p?q=1#frag"));
        rewrite_origin_referer(&mut h, "https://order.prod.lan:8443");
        assert_eq!(
            h.get("referer").unwrap(),
            "https://order.prod.lan:8443/p?q=1#frag"
        );
    }

    #[test]
    fn set_cookie_strips_domain_attr() {
        let out = rewrite_set_cookie(
            &hv("sid=abc; Domain=upstream.lan; Path=/; HttpOnly"),
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "sid=abc; Path=/; HttpOnly");
    }

    #[test]
    fn set_cookie_drops_secure_on_http() {
        let out = rewrite_set_cookie(
            &hv("sid=abc; Path=/; Secure; HttpOnly"),
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "sid=abc; Path=/; HttpOnly");
    }

    #[test]
    fn set_cookie_keeps_secure_on_https() {
        let out = rewrite_set_cookie(
            &hv("sid=abc; Path=/; Secure"),
            "https",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "sid=abc; Path=/; Secure");
    }

    #[test]
    fn set_cookie_preserves_other_attrs() {
        let out = rewrite_set_cookie(
            &hv("sid=abc; Domain=upstream.lan; Path=/api; Max-Age=3600; SameSite=Lax; HttpOnly"),
            "http",
        )
        .unwrap();
        assert_eq!(
            out.to_str().unwrap(),
            "sid=abc; Path=/api; Max-Age=3600; SameSite=Lax; HttpOnly"
        );
    }

    #[test]
    fn set_cookie_handles_value_with_equals() {
        // Cookie values may contain '=' (e.g. base64 padding).
        let out = rewrite_set_cookie(
            &hv("token=YWJjZA==; Domain=upstream.lan; Path=/"),
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "token=YWJjZA==; Path=/");
    }

    #[test]
    fn rewrite_handles_default_ports() {
        // Target uses default https port (implicit 443); Location includes :443 explicitly.
        let out = rewrite_location(
            &hv("https://order.prod.lan:443/login"),
            "https://order.prod.lan",
            "order.localhost:8888",
            "http",
        )
        .unwrap();
        assert_eq!(out.to_str().unwrap(), "http://order.localhost:8888/login");
    }
}
