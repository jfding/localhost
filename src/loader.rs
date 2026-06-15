use anyhow::{anyhow, Context, Result};
use arc_swap::ArcSwap;
use notify::{EventKind, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use crate::upstream::LoadedConfig;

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

pub type ConfigHandle = Arc<ArcSwap<LoadedConfig>>;

pub fn load_from_path(path: &Path) -> Result<LoadedConfig> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("reading {}: {e}", path.display()))?;
    let cfg = crate::config::Config::from_toml(&raw)
        .map_err(|e| anyhow!("parsing {}: {e}", path.display()))?;
    LoadedConfig::build(cfg).map_err(|e| anyhow!("validating {}: {e}", path.display()))
}

/// Spawns a `notify` watcher on the parent dir; on any modify/create event
/// targeting `path`, reload and swap. Returns the watcher (drop = stop watching).
pub fn spawn_watcher(path: PathBuf, handle: ConfigHandle) -> Result<notify::RecommendedWatcher> {
    let watched = path.canonicalize().unwrap_or(path.clone());
    let parent = watched
        .parent()
        .ok_or_else(|| anyhow!("config path has no parent: {}", watched.display()))?
        .to_path_buf();
    let target = watched.clone();
    let handle_inner = handle.clone();

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        if !matches!(
            event.kind,
            EventKind::Modify(_) | EventKind::Create(_)
        ) {
            return;
        }
        if !event.paths.iter().any(|p| {
            p.canonicalize().map(|c| c == target).unwrap_or(false)
                || *p == target
        }) {
            return;
        }
        match load_from_path(&target) {
            Ok(loaded) => {
                handle_inner.store(Arc::new(loaded));
                tracing::info!(path = %target.display(), "config reloaded");
            }
            Err(e) => {
                tracing::warn!(error = %e, "config reload failed; keeping previous");
            }
        }
    })?;
    watcher.watch(&parent, RecursiveMode::NonRecursive).context("watcher.watch")?;
    Ok(watcher)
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

#[cfg(test)]
mod tests_reload {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn reload_swaps_active_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.toml");
        std::fs::write(
            &path,
            r#"
                [services.a]
                host = "a.localhost"
                target = "http://a.lan"
            "#,
        )
        .unwrap();

        let initial = load_from_path(&path).unwrap();
        let handle: ConfigHandle = Arc::new(ArcSwap::from(Arc::new(initial)));
        let _watcher = spawn_watcher(path.clone(), handle.clone()).unwrap();
        assert!(handle.load().config.services.contains_key("a"));

        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        writeln!(
            f,
            r#"
                [services.b]
                host = "b.localhost"
                target = "http://b.lan"
            "#
        )
        .unwrap();
        drop(f);

        // notify is filesystem-dependent; poll for up to 2s
        let mut got = false;
        for _ in 0..40 {
            if handle.load().config.services.contains_key("b") {
                got = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(got, "config did not reload within 2s");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bad_reload_preserves_previous() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.toml");
        std::fs::write(
            &path,
            r#"
                [services.a]
                host = "a.localhost"
                target = "http://a.lan"
            "#,
        )
        .unwrap();

        let initial = load_from_path(&path).unwrap();
        let handle: ConfigHandle = Arc::new(ArcSwap::from(Arc::new(initial)));
        let _watcher = spawn_watcher(path.clone(), handle.clone()).unwrap();

        std::fs::write(&path, "this is = not toml = at all").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        // 'a' should still be present
        assert!(handle.load().config.services.contains_key("a"));
    }
}
