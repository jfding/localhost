use crate::config::{Config, ConfigError};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    pub clients: HashMap<String, reqwest::Client>,
}

impl LoadedConfig {
    /// Interpolate env-vars, validate, then build one reqwest::Client per service rule.
    pub fn build(config: Config) -> Result<Self, ConfigError> {
        let config = config.interpolate_all()?.validate()?;
        let mut clients = HashMap::with_capacity(config.services.len());
        for (name, rule) in &config.services {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_millis(rule.timeout_ms))
                .danger_accept_invalid_certs(rule.insecure_skip_verify)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| ConfigError::Invalid {
                    field: format!("services.{name}"),
                    reason: format!("failed to build HTTP client: {e}"),
                })?;
            clients.insert(name.clone(), client);
        }
        Ok(Self { config, clients })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_clients_for_each_rule() {
        let raw = r#"
            [services.a]
            target = "http://a.lan"
            [services.b]
            target = "https://b.lan"
            insecure_skip_verify = true
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        let loaded = LoadedConfig::build(cfg).unwrap();
        assert!(loaded.clients.contains_key("a"));
        assert!(loaded.clients.contains_key("b"));
    }

    #[test]
    fn rejects_bad_target_at_build() {
        let raw = r#"
            [services.bad]
            target = "not a url"
        "#;
        let cfg = Config::from_toml(raw).unwrap();
        let err = LoadedConfig::build(cfg).unwrap_err();
        assert!(format!("{err}").contains("not a valid URL"));
    }
}
