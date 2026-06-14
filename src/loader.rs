use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// Resolve the config file path in priority order:
/// 1. explicit CLI arg
/// 2. LOCALHOST_CONFIG env var
/// 3. ./localhost.toml in CWD
/// 4. error
pub fn resolve_config_path(cli_arg: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = cli_arg {
        return Ok(p.to_path_buf());
    }
    if let Ok(env) = std::env::var("LOCALHOST_CONFIG") {
        if !env.is_empty() {
            return Ok(PathBuf::from(env));
        }
    }
    let cwd_default = PathBuf::from("./localhost.toml");
    if cwd_default.exists() {
        return Ok(cwd_default);
    }
    Err(anyhow!(
        "no config found: pass --config, set LOCALHOST_CONFIG, or create ./localhost.toml"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn cli_arg_wins() {
        // SAFETY: single-threaded test context
        unsafe { std::env::set_var("LOCALHOST_CONFIG", "/never/used") };
        let cli = PathBuf::from("/from/cli.toml");
        let got = resolve_config_path(Some(&cli)).unwrap();
        assert_eq!(got, cli);
    }

    #[test]
    fn env_used_when_no_cli() {
        // SAFETY: single-threaded test context
        unsafe { std::env::set_var("LOCALHOST_CONFIG", "/from/env.toml") };
        let got = resolve_config_path(None).unwrap();
        assert_eq!(got, PathBuf::from("/from/env.toml"));
        // SAFETY: single-threaded test context
        unsafe { std::env::remove_var("LOCALHOST_CONFIG") };
    }

    #[test]
    fn errors_when_nothing_found() {
        // SAFETY: single-threaded test context
        unsafe { std::env::remove_var("LOCALHOST_CONFIG") };
        // run in tempdir to ensure no ./localhost.toml exists
        let dir = tempfile::tempdir().unwrap();
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        let err = resolve_config_path(None).unwrap_err();
        std::env::set_current_dir(old).unwrap();
        assert!(format!("{err}").contains("no config found"));
    }
}
