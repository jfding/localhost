use crate::config::{Config, ConfigError};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    pub clients: HashMap<String, reqwest::Client>,
    /// Lowercased host → service name. Built once at load; lookup is hot path.
    pub hosts: HashMap<String, String>,
}

impl LoadedConfig {
    /// Interpolate env-vars, validate, then build one reqwest::Client per service rule
    /// and an index from host (lowercased) → service name.
    pub fn build(config: Config) -> Result<Self, ConfigError> {
        let config = config.interpolate_all()?.validate()?;
        let mut clients = HashMap::with_capacity(config.services.len());
        let mut hosts: HashMap<String, String> = HashMap::with_capacity(config.services.len());
        for (name, rule) in &config.services {
            let mut builder = reqwest::Client::builder()
                .timeout(Duration::from_millis(rule.timeout_ms))
                .danger_accept_invalid_certs(rule.insecure_skip_verify)
                .redirect(reqwest::redirect::Policy::none());
            if let Some(s5) = rule.socks5.as_deref() {
                let proxy = reqwest::Proxy::all(s5).map_err(|e| ConfigError::Invalid {
                    field: format!("services.{name}.socks5"),
                    reason: format!("failed to configure SOCKS5 proxy: {e}"),
                })?;
                builder = builder.proxy(proxy);
            }
            let client = builder.build().map_err(|e| ConfigError::Invalid {
                field: format!("services.{name}"),
                reason: format!("failed to build HTTP client: {e}"),
            })?;
            clients.insert(name.clone(), client);

            let host_key = rule.host.to_ascii_lowercase();
            if let Some(prev) = hosts.insert(host_key.clone(), name.clone()) {
                return Err(ConfigError::DuplicateHost {
                    host: host_key,
                    first: prev,
                    second: name.clone(),
                });
            }
        }
        Ok(Self { config, clients, hosts })
    }

    /// Look up a service name by Host header value. Strips any `:port` suffix
    /// and compares case-insensitively.
    pub fn service_for_host(&self, host_header: &str) -> Option<&str> {
        let hostname = host_header.split(':').next().unwrap_or(host_header);
        let key = hostname.to_ascii_lowercase();
        self.hosts.get(&key).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_clients_and_host_index() {
        let raw = r#"
            [services.a]
            host = "a.localhost"
            target = "http://a.lan"
            [services.b]
            host = "B.Localhost"
            target = "https://b.lan"
            insecure_skip_verify = true
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        let loaded = LoadedConfig::build(cfg).unwrap();
        assert!(loaded.clients.contains_key("a"));
        assert!(loaded.clients.contains_key("b"));
        assert_eq!(loaded.service_for_host("a.localhost"), Some("a"));
        assert_eq!(loaded.service_for_host("A.LOCALHOST"), Some("a"));
        assert_eq!(loaded.service_for_host("b.localhost:8888"), Some("b"));
        assert_eq!(loaded.service_for_host("missing.localhost"), None);
    }

    #[test]
    fn rejects_bad_target_at_build() {
        let raw = r#"
            [services.bad]
            host = "bad.localhost"
            target = "not a url"
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        let err = LoadedConfig::build(cfg).unwrap_err();
        assert!(format!("{err}").contains("not a valid URL"));
    }

    #[test]
    fn builds_client_with_socks5_proxy() {
        let raw = r#"
            [services.proxied]
            host = "proxied.localhost"
            target = "http://upstream.lan"
            socks5 = "socks5h://127.0.0.1:1080"
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        let loaded = LoadedConfig::build(cfg).unwrap();
        assert!(loaded.clients.contains_key("proxied"));
    }

    #[test]
    fn rejects_duplicate_host() {
        let raw = r#"
            [services.one]
            host = "shared.localhost"
            target = "http://one.lan"
            [services.two]
            host = "Shared.Localhost"
            target = "http://two.lan"
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        let err = LoadedConfig::build(cfg).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("duplicate host"), "got: {msg}");
        assert!(msg.contains("shared.localhost"), "got: {msg}");
    }
}
