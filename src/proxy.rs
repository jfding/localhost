use crate::error::ProxyError;
use crate::loader::ConfigHandle;
use bytes::Bytes;
use futures_util::TryStreamExt;
use http::{HeaderValue, Request, Response};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use std::net::IpAddr;
use std::time::Instant;
use uuid::Uuid;

type BoxedBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

pub async fn handle(
    req: Request<Incoming>,
    config: ConfigHandle,
    client_ip: IpAddr,
) -> Result<Response<BoxedBody>, std::convert::Infallible> {
    let started = Instant::now();
    let req_id = extract_or_mint_request_id(&req);

    match handle_inner(req, &config, client_ip, &req_id).await {
        Ok((service_name, resp)) => {
            let status = resp.status().as_u16();
            tracing::info!(
                req_id = %req_id,
                service = %service_name.as_deref().unwrap_or("-"),
                status,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "request"
            );
            Ok(resp)
        }
        Err((service_name, err)) => {
            let status = err.status().as_u16();
            tracing::warn!(
                req_id = %req_id,
                service = %service_name.as_deref().unwrap_or("-"),
                status,
                elapsed_ms = started.elapsed().as_millis() as u64,
                error = %err,
                "request failed"
            );
            let mut resp = err.into_response();
            if let Ok(v) = HeaderValue::from_str(&req_id) {
                resp.headers_mut().insert("x-request-id", v);
            }
            // Convert Full<Bytes> (Error=Infallible) to BoxedBody (Error=io::Error).
            let (parts, body) = resp.into_parts();
            let boxed = body
                .map_err(|never| match never {})
                .boxed();
            Ok(Response::from_parts(parts, boxed))
        }
    }
}

fn extract_or_mint_request_id(req: &Request<Incoming>) -> String {
    req.headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

async fn handle_inner(
    req: Request<Incoming>,
    config: &ConfigHandle,
    client_ip: IpAddr,
    req_id: &str,
) -> Result<(Option<String>, Response<BoxedBody>), (Option<String>, ProxyError)> {
    // 1. Reject upgrades.
    if req.headers().get("upgrade").is_some() {
        return Err((None, ProxyError::UpgradeNotSupported));
    }

    // 2. Snapshot the active config for the duration of this request.
    let loaded = config.load_full();

    // 3. Parse the path into <service>/<rest>.
    let path = req.uri().path().to_string();
    let (service_name, remainder) = match split_service(&path) {
        Some(p) => p,
        None => return Err((None, ProxyError::NoRoute(path))),
    };

    let rule = match loaded.config.services.get(&service_name) {
        Some(r) => r.clone(),
        None => return Err((Some(service_name.clone()), ProxyError::NoRoute(service_name))),
    };
    let client = loaded
        .clients
        .get(&service_name)
        .cloned()
        .expect("client cache must be in sync with config");

    // 4. Build upstream URL.
    let forward_path = if rule.strip_prefix { &remainder } else { &path };
    let query = req.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    let upstream_url = format!(
        "{}{}{}",
        rule.target.trim_end_matches('/'),
        forward_path,
        query
    );

    // 5. Build outgoing request: method, headers, streamed body.
    let original_host = req
        .headers()
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(&loaded.config.server.listen)
        .to_string();

    let (parts, body) = req.into_parts();
    let mut headers = parts.headers;
    crate::headers::strip_hop_by_hop(&mut headers);
    crate::headers::inject_x_forwarded(&mut headers, client_ip, &original_host);
    crate::headers::apply_inject(&mut headers, &rule.inject_headers);
    headers.remove(http::header::HOST); // reqwest sets this from URL
    if let Ok(v) = HeaderValue::from_str(req_id) {
        headers.insert("x-request-id", v);
    }

    // Stream the inbound body as a reqwest::Body.
    let body_stream = http_body_util::BodyStream::new(body)
        .try_filter_map(|frame: Frame<Bytes>| async move {
            Ok(frame.into_data().ok())
        });
    let reqwest_body = reqwest::Body::wrap_stream(body_stream);

    let target_for_err = rule.target.clone();
    let timeout_ms = rule.timeout_ms;

    let upstream_resp = client
        .request(parts.method.clone(), &upstream_url)
        .headers(headers)
        .body(reqwest_body)
        .send()
        .await
        .map_err(|e| {
            (
                Some(service_name.clone()),
                ProxyError::from_reqwest(&target_for_err, timeout_ms, e),
            )
        })?;

    // 6. Map upstream response back into hyper::Response with streaming body.
    let status = upstream_resp.status();
    let mut resp_headers = upstream_resp.headers().clone();
    crate::headers::strip_hop_by_hop(&mut resp_headers);

    // Rewrite Location on 3xx so redirects don't leak the upstream hostname.
    if status.is_redirection() {
        if let Some(loc) = resp_headers.get(http::header::LOCATION).cloned() {
            if let Some(new_loc) = crate::headers::rewrite_location(
                &loc,
                &rule.target,
                rule.strip_prefix,
                &service_name,
                &original_host,
                "http",
            ) {
                resp_headers.insert(http::header::LOCATION, new_loc);
            }
        }
    }
    let stream = upstream_resp
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
        .map_ok(Frame::data);
    let body: BoxedBody = StreamBody::new(stream).boxed();

    let mut response = Response::builder()
        .status(status)
        .body(body)
        .map_err(|e| (Some(service_name.clone()), ProxyError::Internal(e.to_string())))?;
    *response.headers_mut() = resp_headers;
    if let Ok(v) = HeaderValue::from_str(req_id) {
        response.headers_mut().insert("x-request-id", v);
    }

    Ok((Some(service_name), response))
}

/// Split `/foo/bar/baz` → ("foo", "/bar/baz"). Returns None for `/` or empty.
fn split_service(path: &str) -> Option<(String, String)> {
    let trimmed = path.strip_prefix('/')?;
    if trimmed.is_empty() { return None; }
    match trimmed.find('/') {
        Some(i) => {
            let (name, rest) = trimmed.split_at(i);
            if name.is_empty() { None } else { Some((name.to_string(), rest.to_string())) }
        }
        None => Some((trimmed.to_string(), "/".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_simple() {
        assert_eq!(
            split_service("/order-svc/customers/42"),
            Some(("order-svc".into(), "/customers/42".into()))
        );
    }

    #[test]
    fn split_root() {
        assert_eq!(split_service("/"), None);
        assert_eq!(split_service(""), None);
    }

    #[test]
    fn split_service_only() {
        assert_eq!(
            split_service("/order-svc"),
            Some(("order-svc".into(), "/".into()))
        );
    }
}
