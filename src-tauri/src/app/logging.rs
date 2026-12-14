use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tauri::Manager;
use url::Url;

pub const MAX_LOG_FILE_BYTES: u128 = 2 * 1024 * 1024;
pub const KEEP_LOG_FILES: usize = 5;

struct ActiveLogDir(Option<PathBuf>);

pub fn logs_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.try_state::<ActiveLogDir>().and_then(|dir| dir.0.clone())
}

fn log_plugin(dir: Option<&Path>) -> tauri::plugin::TauriPlugin<tauri::Wry> {
    use tauri_plugin_log::{Builder, RotationStrategy, Target, TargetKind, TimezoneStrategy};

    let mut builder = Builder::new().targets([Target::new(TargetKind::Stdout)]);
    if let Some(dir) = dir {
        builder = builder.target(Target::new(TargetKind::Folder {
            path: dir.to_owned(),
            file_name: Some("codex-app-manager".into()),
        }));
    }
    builder
        .level(if cfg!(debug_assertions) { log::LevelFilter::Debug } else { log::LevelFilter::Info })
        .level_for("tao", log::LevelFilter::Warn)
        .level_for("wry", log::LevelFilter::Warn)
        .max_file_size(MAX_LOG_FILE_BYTES)
        .rotation_strategy(RotationStrategy::KeepAll)
        .timezone_strategy(TimezoneStrategy::UseLocal)
        .format(|out, message, record| {
            out.finish(format_args!("[{}] [{}] [{}:{}] {}", record.level(), record.target(),
                record.file().unwrap_or("?"), record.line().unwrap_or(0), message))
        })
        .build()
}

pub(crate) fn install(app: &tauri::AppHandle) -> tauri::Result<()> {
    // Register the real writer once on the healthy path. Registration can also
    // fail when an existing file cannot be opened or rotated in a writable dir.
    let primary = app.path().app_log_dir().and_then(|dir| {
        app.plugin(log_plugin(Some(&dir)))?;
        Ok(dir)
    });
    let active = match primary {
        Ok(dir) => Some(dir),
        Err(primary_error) => {
            let fallback = std::env::temp_dir().join(&app.config().identifier).join("logs");
            match app.plugin(log_plugin(Some(&fallback))) {
                Ok(()) => {
                    log::warn!("default log unavailable: {primary_error}; using {}", fallback.display());
                    Some(fallback)
                }
                Err(fallback_error) => {
                    app.plugin(log_plugin(None))?;
                    log::warn!("file logging unavailable: default={primary_error}; temporary={fallback_error}");
                    None
                }
            }
        }
    };
    app.manage(ActiveLogDir(active));
    Ok(())
}

/// Finalizer reports must survive removal of the Tauri app-data directory.
/// This path is intentionally independent from `app_log_dir()` and from all
/// product cleanup roots.
pub fn stable_uninstall_reports_dir() -> PathBuf {
    std::env::temp_dir()
        .join("CodexAppManager")
        .join("uninstall-reports")
}

pub fn redact_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw.trim()) else {
        return "<invalid-url>".to_string();
    };
    let Some(host) = url.host_str() else {
        return "<invalid-url>".to_string();
    };
    let mut redacted = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        redacted.push(':');
        redacted.push_str(&port.to_string());
    }
    redacted
}

pub fn prune_old_logs(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut logs = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("codex-app-manager") && name.contains(".log"))
        })
        .map(|path| {
            let modified = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect::<Vec<_>>();
    logs.sort_by(|(mtime_a, path_a), (mtime_b, path_b)| {
        mtime_b
            .cmp(mtime_a)
            .then_with(|| path_b.file_name().cmp(&path_a.file_name()))
    });
    for (_, path) in logs.into_iter().skip(keep) {
        match std::fs::remove_file(&path) {
            Ok(()) => {
                let path = path.display();
                log::debug!("pruned old log file path={path}");
            }
            Err(err) => log::warn!(
                "failed to prune old log file path={} error={err}",
                path.display()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{prune_old_logs, redact_url, stable_uninstall_reports_dir};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("{name}-{}", std::process::id()))
    }

    #[test]
    fn redact_url_keeps_only_origin() {
        assert_eq!(
            redact_url("https://u:p@example.com:8443/a/b?x=1#frag"),
            "https://example.com:8443"
        );
        assert_eq!(redact_url("http://127.0.0.1/path"), "http://127.0.0.1");
        assert_eq!(redact_url("127.0.0.1/path"), "<invalid-url>");
        assert_eq!(redact_url("not a url"), "<invalid-url>");
    }

    #[test]
    fn prune_old_logs_keeps_newest_by_mtime_then_name() {
        let dir = temp_dir("codex-manager-log-prune");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for idx in 0..7 {
            std::fs::write(dir.join(format!("codex-app-manager.{idx}.log")), b"log").unwrap();
        }
        std::fs::write(dir.join("other.log"), b"keep").unwrap();

        prune_old_logs(&dir, 5);

        let mut names = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            vec![
                "codex-app-manager.2.log",
                "codex-app-manager.3.log",
                "codex-app-manager.4.log",
                "codex-app-manager.5.log",
                "codex-app-manager.6.log",
                "other.log",
            ]
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prune_old_logs_tolerates_missing_dir() {
        prune_old_logs(&temp_dir("codex-manager-log-missing"), 5);
    }

    #[test]
    fn uninstall_reports_are_outside_app_log_root() {
        let reports = stable_uninstall_reports_dir();
        let app_root = directories::BaseDirs::new().map(|base| {
            base.data_local_dir()
                .join("io.github.wangnov.codexappmanager")
        });
        assert!(app_root.is_none() || !reports.starts_with(app_root.unwrap()));
        assert!(reports.ends_with(std::path::Path::new("CodexAppManager/uninstall-reports")));
    }
}
