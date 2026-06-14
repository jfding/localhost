use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub services: HashMap<String, ServiceRule>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { listen: default_listen() }
    }
}

fn default_listen() -> String {
    "127.0.0.1:8888".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServiceRule {
    pub target: String,
    #[serde(default = "default_true")]
    pub strip_prefix: bool,
    #[serde(default)]
    pub insecure_skip_verify: bool,
    #[serde(default)]
    pub inject_headers: HashMap<String, String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_true() -> bool { true }
fn default_timeout_ms() -> u64 { 30_000 }

impl Config {
    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_example() {
        let raw = r#"
            [server]
            listen = "127.0.0.1:9000"

            [services.order-svc]
            target = "https://order.prod.lan:8443"
            strip_prefix = false
            insecure_skip_verify = true
            inject_headers = { Authorization = "Bearer token" }
            timeout_ms = 5000
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.server.listen, "127.0.0.1:9000");
        let r = cfg.services.get("order-svc").unwrap();
        assert_eq!(r.target, "https://order.prod.lan:8443");
        assert!(!r.strip_prefix);
        assert!(r.insecure_skip_verify);
        assert_eq!(r.inject_headers.get("Authorization").unwrap(), "Bearer token");
        assert_eq!(r.timeout_ms, 5000);
    }

    #[test]
    fn applies_defaults() {
        let raw = r#"
            [services.foo]
            target = "http://foo.lan"
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.server.listen, "127.0.0.1:8888");
        let r = cfg.services.get("foo").unwrap();
        assert!(r.strip_prefix);
        assert!(!r.insecure_skip_verify);
        assert!(r.inject_headers.is_empty());
        assert_eq!(r.timeout_ms, 30_000);
    }
}
