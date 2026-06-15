use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use thiserror::Error;

static INTERP_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$\$\{|\$\{([^}]+)\}").unwrap());

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config field '{field}' references unset env var '{var}'")]
    MissingEnv { field: String, var: String },
    #[error("config field '{field}' is invalid: {reason}")]
    Invalid { field: String, reason: String },
    #[error("duplicate host '{host}' on services '{first}' and '{second}'")]
    DuplicateHost { host: String, first: String, second: String },
    #[error("config parse error: {0}")]
    Parse(#[from] toml::de::Error),
}

pub fn interpolate(raw: &str, field_path: &str) -> Result<String, ConfigError> {
    let mut result = String::with_capacity(raw.len());
    let mut last_end = 0;
    for cap in INTERP_RE.captures_iter(raw) {
        let m = cap.get(0).unwrap();
        result.push_str(&raw[last_end..m.start()]);
        if m.as_str() == "$${" {
            result.push_str("${");
        } else {
            let var = cap.get(1).unwrap().as_str();
            let value = std::env::var(var).map_err(|_| ConfigError::MissingEnv {
                field: field_path.to_string(),
                var: var.to_string(),
            })?;
            result.push_str(&value);
        }
        last_end = m.end();
    }
    result.push_str(&raw[last_end..]);
    Ok(result)
}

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
    pub host: String,
    pub target: String,
    #[serde(default)]
    pub insecure_skip_verify: bool,
    #[serde(default)]
    pub inject_headers: HashMap<String, String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Optional SOCKS5 proxy URL used to reach the upstream `target`.
    /// Accepted schemes: `socks5://` (client resolves DNS) and `socks5h://`
    /// (proxy resolves DNS). Userinfo (`user:pass@`) is honored if present.
    #[serde(default)]
    pub socks5: Option<String>,
    /// Rewrite outbound `Origin` and `Referer` headers so they look like they
    /// came from the upstream origin. Lets upstream CSRF middlewares pass
    /// (Django, Spring Security, Rails, Laravel etc. compare Origin/Referer
    /// against the request host, which is the upstream's hostname).
    #[serde(default)]
    pub rewrite_origin: bool,
}

fn default_timeout_ms() -> u64 { 30_000 }

impl Config {
    pub fn from_toml(s: &str) -> Result<Self, ConfigError> {
        let cfg: Config = toml::from_str(s)?;
        Ok(cfg)
    }

    pub fn validate(self) -> Result<Self, ConfigError> {
        static NAME_RE: Lazy<Regex> =
            Lazy::new(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9-]*$").unwrap());
        static HOST_RE: Lazy<Regex> =
            Lazy::new(|| Regex::new(r"^[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?(\.[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?)*$").unwrap());
        for (name, rule) in &self.services {
            if !NAME_RE.is_match(name) {
                return Err(ConfigError::Invalid {
                    field: format!("services.{name}"),
                    reason: "service name must match ^[a-zA-Z0-9][a-zA-Z0-9-]*$".into(),
                });
            }
            if rule.host.trim().is_empty() {
                return Err(ConfigError::Invalid {
                    field: format!("services.{name}.host"),
                    reason: "host is empty".into(),
                });
            }
            if !HOST_RE.is_match(&rule.host) {
                return Err(ConfigError::Invalid {
                    field: format!("services.{name}.host"),
                    reason: format!(
                        "host must be a bare hostname (no scheme, port, or path): {}",
                        rule.host
                    ),
                });
            }
            if rule.target.trim().is_empty() {
                return Err(ConfigError::Invalid {
                    field: format!("services.{name}.target"),
                    reason: "target is empty".into(),
                });
            }
            if reqwest::Url::parse(&rule.target).is_err() {
                return Err(ConfigError::Invalid {
                    field: format!("services.{name}.target"),
                    reason: format!("not a valid URL: {}", rule.target),
                });
            }
            if let Some(s5) = rule.socks5.as_deref() {
                let trimmed = s5.trim();
                if trimmed.is_empty() {
                    return Err(ConfigError::Invalid {
                        field: format!("services.{name}.socks5"),
                        reason: "socks5 is empty".into(),
                    });
                }
                let url = reqwest::Url::parse(trimmed).map_err(|_| ConfigError::Invalid {
                    field: format!("services.{name}.socks5"),
                    reason: format!("not a valid URL: {trimmed}"),
                })?;
                match url.scheme() {
                    "socks5" | "socks5h" => {}
                    other => {
                        return Err(ConfigError::Invalid {
                            field: format!("services.{name}.socks5"),
                            reason: format!("unsupported scheme '{other}': expected socks5:// or socks5h://"),
                        });
                    }
                }
                if url.host_str().is_none() {
                    return Err(ConfigError::Invalid {
                        field: format!("services.{name}.socks5"),
                        reason: "socks5 URL has no host".into(),
                    });
                }
            }
        }
        Ok(self)
    }

    pub fn interpolate_all(mut self) -> Result<Self, ConfigError> {
        self.server.listen = interpolate(&self.server.listen, "server.listen")?;
        for (name, rule) in self.services.iter_mut() {
            let base = format!("services.{name}");
            rule.host = interpolate(&rule.host, &format!("{base}.host"))?;
            rule.target = interpolate(&rule.target, &format!("{base}.target"))?;
            if let Some(s5) = rule.socks5.take() {
                rule.socks5 = Some(interpolate(&s5, &format!("{base}.socks5"))?);
            }
            let mut new_headers = std::collections::HashMap::with_capacity(rule.inject_headers.len());
            for (k, v) in rule.inject_headers.drain() {
                let path = format!("{base}.inject_headers.{k}");
                let v2 = interpolate(&v, &path)?;
                new_headers.insert(k, v2);
            }
            rule.inject_headers = new_headers;
        }
        Ok(self)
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
            host = "order.localhost"
            target = "https://order.prod.lan:8443"
            insecure_skip_verify = true
            inject_headers = { Authorization = "Bearer token" }
            timeout_ms = 5000
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.server.listen, "127.0.0.1:9000");
        let r = cfg.services.get("order-svc").unwrap();
        assert_eq!(r.host, "order.localhost");
        assert_eq!(r.target, "https://order.prod.lan:8443");
        assert!(r.insecure_skip_verify);
        assert_eq!(r.inject_headers.get("Authorization").unwrap(), "Bearer token");
        assert_eq!(r.timeout_ms, 5000);
    }

    #[test]
    fn applies_defaults() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "http://foo.lan"
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.server.listen, "127.0.0.1:8888");
        let r = cfg.services.get("foo").unwrap();
        assert!(!r.insecure_skip_verify);
        assert!(r.inject_headers.is_empty());
        assert_eq!(r.timeout_ms, 30_000);
    }

    #[test]
    fn interpolates_var() {
        // SAFETY: single-threaded test, no other threads reading this var
        unsafe { std::env::set_var("TEST_INTERP_VAR", "hello") };
        let out = interpolate("prefix-${TEST_INTERP_VAR}-suffix", "field.x").unwrap();
        assert_eq!(out, "prefix-hello-suffix");
    }

    #[test]
    fn fail_fast_on_missing_var() {
        // SAFETY: single-threaded test, no other threads reading this var
        unsafe { std::env::remove_var("DEFINITELY_UNSET_VAR_QQ") };
        let err = interpolate("x-${DEFINITELY_UNSET_VAR_QQ}-y", "field.y").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("DEFINITELY_UNSET_VAR_QQ"));
        assert!(msg.contains("field.y"));
    }

    #[test]
    fn escapes_dollar_brace() {
        let out = interpolate("price is $${100}", "field.z").unwrap();
        assert_eq!(out, "price is ${100}");
    }

    #[test]
    fn leaves_lone_dollar_alone() {
        let out = interpolate("$cash $5", "field.w").unwrap();
        assert_eq!(out, "$cash $5");
    }

    #[test]
    fn interpolate_all_applies_to_target_and_headers() {
        // SAFETY: single-threaded test, no other threads reading these vars
        unsafe {
            std::env::set_var("TEST_HOST", "internal.lan");
            std::env::set_var("TEST_TOKEN", "abc123");
        }
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "https://${TEST_HOST}:8443"
            inject_headers = { Authorization = "Bearer ${TEST_TOKEN}" }
        "#;
        let cfg = Config::from_toml(raw).unwrap().interpolate_all().unwrap();
        let r = cfg.services.get("foo").unwrap();
        assert_eq!(r.target, "https://internal.lan:8443");
        assert_eq!(r.inject_headers.get("Authorization").unwrap(), "Bearer abc123");
    }

    #[test]
    fn rejects_underscore_prefix() {
        let raw = r#"
            [services._admin]
            host = "admin.localhost"
            target = "http://x"
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        assert!(format!("{err}").contains("_admin"));
    }

    #[test]
    fn rejects_slash_in_name() {
        let raw = r#"
            [services."foo/bar"]
            host = "foo.localhost"
            target = "http://x"
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        assert!(format!("{err}").contains("foo/bar"));
    }

    #[test]
    fn rejects_empty_target() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = ""
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        assert!(format!("{err}").contains("target"));
    }

    #[test]
    fn rejects_host_with_port() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost:8888"
            target = "http://x"
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        assert!(format!("{err}").contains("host"));
    }

    #[test]
    fn rejects_host_with_scheme() {
        let raw = r#"
            [services.foo]
            host = "http://foo.localhost"
            target = "http://x"
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        assert!(format!("{err}").contains("host"));
    }

    #[test]
    fn parses_socks5_field() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "http://foo.lan"
            socks5 = "socks5://127.0.0.1:1080"
        "#;
        let cfg = Config::from_toml(raw).unwrap().validate().unwrap();
        let r = cfg.services.get("foo").unwrap();
        assert_eq!(r.socks5.as_deref(), Some("socks5://127.0.0.1:1080"));
    }

    #[test]
    fn accepts_socks5h_with_auth() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "http://foo.lan"
            socks5 = "socks5h://user:pass@proxy.lan:1080"
        "#;
        Config::from_toml(raw).unwrap().validate().unwrap();
    }

    #[test]
    fn rejects_socks5_with_bad_scheme() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "http://foo.lan"
            socks5 = "http://127.0.0.1:1080"
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("socks5"), "got: {msg}");
        assert!(msg.contains("scheme"), "got: {msg}");
    }

    #[test]
    fn rejects_socks5_without_host() {
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "http://foo.lan"
            socks5 = "socks5://"
        "#;
        let err = Config::from_toml(raw).unwrap().validate().unwrap_err();
        assert!(format!("{err}").contains("socks5"));
    }

    #[test]
    fn interpolate_all_applies_to_socks5() {
        // SAFETY: single-threaded test, no other threads reading this var
        unsafe { std::env::set_var("TEST_SOCKS_HOST", "10.0.0.5") };
        let raw = r#"
            [services.foo]
            host = "foo.localhost"
            target = "http://foo.lan"
            socks5 = "socks5://${TEST_SOCKS_HOST}:1080"
        "#;
        let cfg = Config::from_toml(raw).unwrap().interpolate_all().unwrap();
        let r = cfg.services.get("foo").unwrap();
        assert_eq!(r.socks5.as_deref(), Some("socks5://10.0.0.5:1080"));
    }

    #[test]
    fn accepts_valid_names() {
        let raw = r#"
            [services.order-svc]
            host = "order.localhost"
            target = "http://x"
            [services.svc2]
            host = "svc2.localhost"
            target = "http://y"
        "#;
        Config::from_toml(raw).unwrap().validate().unwrap();
    }
}
