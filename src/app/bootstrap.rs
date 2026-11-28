//! 启动辅助：默认配置、单实例锁、哨兵文件、配置持久化与终止信号。

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::config::{AuthFile, SbotConfig};

// ---------------------------------------------------------------------------
// 启动辅助
// ---------------------------------------------------------------------------

pub(super) fn ensure_default_config(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    // 序列化默认值会用空数组占住表数组的键，之后追加 [[monitor]] 等段落就会冲突。
    // 写带说明的样例，让这些段落可以直接追加到文件末尾。
    let text = include_bytes!("../../skills/sbot-deploy/references/sbot.example.toml");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(text)
                .with_context(|| format!("cannot write {}", path.display()))?;
            info!(path = %path.display(), "created default configuration");
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(anyhow::anyhow!("cannot create {}: {error}", path.display())),
    }
}

pub(super) fn report_missing_credentials(config: &SbotConfig, auth: &AuthFile) {
    let referenced = config
        .agent
        .available_models
        .iter()
        .filter_map(|reference| {
            reference
                .split_once('/')
                .map(|(provider, _)| provider.to_owned())
        });
    let missing = auth.missing_providers(referenced);
    if !missing.is_empty() {
        warn!(
            providers = ?missing,
            "missing API keys in auth.json; models from these providers are unavailable"
        );
    }
}

pub(super) struct InstanceLock {
    file: std::fs::File,
    path: PathBuf,
}

impl InstanceLock {
    pub(super) fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("cannot open lock file {}", path.display()))?;
        let pid_path = path.with_file_name("instance.pid");

        if let Err(error) = file.try_lock() {
            let existing = std::fs::read_to_string(&pid_path).unwrap_or_default();
            anyhow::bail!(
                "another sbot instance is already running (lock {} held{}): {error}",
                path.display(),
                if existing.trim().is_empty() {
                    String::new()
                } else {
                    format!(" by pid {}", existing.trim())
                }
            );
        }
        let _ = write!(file, "{}", std::process::id());
        let _ = file.flush();
        let _ = std::fs::write(&pid_path, std::process::id().to_string());
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_file_name("instance.pid"));
    }
}

pub(super) fn write_sentinel(path: &Path) -> Result<()> {
    std::fs::write(path, crate::storage::now_rfc3339())
        .with_context(|| format!("cannot create {}", path.display()))
}

pub(super) fn remove_sentinel(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow::anyhow!("cannot remove {}: {error}", path.display())),
    }
}

/// 把 `[agent]` 里的一个字符串键写回 `sbot.toml`，其余内容（包括注释与排版）不动。
///
/// 调用方持有配置句柄的写锁：agent 写 `/config` 也在同一把锁里读改写这个文件。
pub(super) fn persist_agent_setting(path: &Path, key: &str, value: &str) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut document: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("cannot parse {}", path.display()))?;
    let agent = document
        .entry("agent")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("[agent] in {} is not a table", path.display()))?;
    agent[key] = toml_edit::value(value);
    crate::config::replace_file(path, &document.to_string())
        .with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
pub(super) async fn terminate_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut stream) => {
            stream.recv().await;
        }
        Err(error) => {
            warn!(%error, "cannot install SIGTERM handler");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(not(unix))]
pub(super) async fn terminate_signal() {
    std::future::pending::<()>().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_config_is_the_commented_sample_with_one_disabled_monitor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.toml");
        ensure_default_config(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let mut config = SbotConfig::load(&path).unwrap().config;
        config
            .validate_with_models(&crate::config::ModelsFile::embedded().unwrap())
            .unwrap();
        let monitors = std::mem::take(&mut config.monitor);
        let entries: Vec<_> = monitors
            .iter()
            .map(|monitor| (monitor.name.as_str(), monitor.enabled))
            .collect();
        assert_eq!(
            (
                entries,
                toml::Value::try_from(config).unwrap(),
                text == include_str!("../../skills/sbot-deploy/references/sbot.example.toml"),
            ),
            (
                vec![("at-me", false)],
                toml::Value::try_from(SbotConfig::default()).unwrap(),
                true,
            )
        );
    }

    #[test]
    fn generated_config_accepts_appended_monitor_and_adapter_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.toml");
        ensure_default_config(&path).unwrap();

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(
            r#"
[[monitor]]
name = "security-watch"
source = { internal = { kind = "security" } }

[[adapters]]
name = "example"
command = "python3"
"#
            .as_bytes(),
        )
        .unwrap();
        drop(file);

        let config = SbotConfig::load(&path)
            .expect("tables can be appended to a generated config")
            .config;
        assert_eq!(
            (
                config.monitor[1].name.as_str(),
                config.adapters[0].name.as_str()
            ),
            ("security-watch", "example")
        );
    }

    #[test]
    fn generated_config_can_disable_napcat_without_overwriting_the_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.toml");
        ensure_default_config(&path).unwrap();

        // 改样例里已有的键；插入第二行会让 TOML 解析失败。
        let text = std::fs::read_to_string(&path).unwrap();
        let mut document: toml_edit::DocumentMut = text.parse().unwrap();
        document["napcat"]["enabled"] = toml_edit::value(false);
        let edited = document.to_string();
        std::fs::write(&path, &edited).unwrap();
        ensure_default_config(&path).unwrap();

        let config = SbotConfig::load(&path).unwrap().config;
        assert_eq!(
            (
                std::fs::read_to_string(&path).unwrap() == edited,
                config.napcat.enabled,
                config
                    .monitor
                    .iter()
                    .any(|monitor| monitor.name == "at-me" && !monitor.enabled),
            ),
            (true, false, true)
        );
    }

    #[test]
    fn second_instance_cannot_lock_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.lock");
        let first = InstanceLock::acquire(&path).unwrap();

        let error = InstanceLock::acquire(&path)
            .err()
            .expect("a second instance must not acquire a held lock");
        let prefix = format!(
            "another sbot instance is already running (lock {} held by pid {}): ",
            path.display(),
            std::process::id()
        );
        assert!(error.to_string().starts_with(&prefix), "{error}");

        drop(first);
        assert!(InstanceLock::acquire(&path).is_ok());
    }
}
