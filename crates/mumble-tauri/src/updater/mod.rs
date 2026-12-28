//! Self-contained Tauri auto-updater integration.
//!
//! Everything related to checking for, downloading and installing
//! application updates lives in this module. The rest of the app only
//! interacts with it through:
//!
//! * [`register_plugins`] - call once when building the [`tauri::Builder`].
//! * [`commands`] - re-exported `#[tauri::command]` handlers to register.
//! * [`spawn_startup_check`] - kicks off a background update check on launch
//!   and opens the branded bootstrapper window when an update is available.
//!
//! The branded bootstrapper UI lives in `ui/src/updater/` and is loaded
//! into a dedicated [`tauri::WebviewWindow`] with the label
//! [`UPDATER_WINDOW_LABEL`].

#![cfg(not(target_os = "android"))]

pub(crate) mod commands;
mod manager;
mod window;

pub(crate) use manager::UpdaterState;
pub(crate) use window::{show_main_window, MAIN_WINDOW_LABEL, UPDATER_WINDOW_LABEL};

use std::time::Duration;

use tauri::{Manager, Wry};

/// The main window stays hidden during the startup check, so a network that
/// does not answer must not keep the app from opening.
const STARTUP_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Register the `updater` and `process` Tauri plugins on the builder.
///
/// `process` is needed so the bootstrapper UI can call `relaunch()`
/// after a successful update on macOS / Linux (Windows relaunches
/// automatically as part of the installer flow).
pub(crate) fn register_plugins(builder: tauri::Builder<Wry>) -> tauri::Builder<Wry> {
    builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
}

/// Install the shared [`UpdaterState`] and kick off the background
/// check-on-startup task. Safe to call once from the main `setup` hook.
pub(crate) fn init(app: &tauri::AppHandle) {
    let _ = app.manage(UpdaterState::default());
    load_persisted_prefs(app);
    // The Deck service (`--background`) never shows a window, and the
    // startup check always ends by showing one.
    if !crate::platform::background_mode() {
        spawn_startup_check(app.clone());
    }
}

/// Read `preferences.json` (written by `@tauri-apps/plugin-store`) and
/// hydrate the [`UpdaterState`] before the startup check runs. This
/// avoids a race where the JS in the main webview hasn't yet pushed
/// the user's preferences via the `updater_set_*` commands by the time
/// `spawn_startup_check` decides whether to auto-install.
fn load_persisted_prefs(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<UpdaterState>() else {
        return;
    };
    let Ok(config_dir) = app.path().app_config_dir() else {
        return;
    };
    let path = config_dir.join("preferences.json");
    let Ok(bytes) = std::fs::read(&path) else {
        tracing::debug!("Updater: no persisted preferences at {}", path.display());
        return;
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        tracing::warn!("Updater: preferences.json is not valid JSON");
        return;
    };
    let prefs = json.get("preferences").unwrap_or(&json);
    if let Some(b) = prefs.get("autoInstallUpdates").and_then(serde_json::Value::as_bool) {
        state.set_auto_install(b);
        tracing::info!("Updater: auto-install on startup = {b}");
    }
    if let Some(v) = prefs.get("skippedUpdateVersion").and_then(|v| v.as_str()) {
        state.set_skipped_version(Some(v.to_string()));
    }
}

/// Spawn an async task that checks for updates shortly after launch.
///
/// * If an update is available and not skipped: open the branded
///   bootstrapper window and keep the main window hidden.
/// * Otherwise: reveal the main window immediately.
fn spawn_startup_check(app: tauri::AppHandle) {
    drop(tauri::async_runtime::spawn(async move {
        // Tiny delay so the main webview has a chance to register its
        // `updater_set_auto_install` and `updater_set_skipped_version`
        // preferences before we open the window.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let check = tokio::time::timeout(STARTUP_CHECK_TIMEOUT, commands::run_check(&app))
            .await
            .unwrap_or_else(|_| Err("no answer in time".into()));
        match check {
            Ok(true) => {
                let auto = app
                    .try_state::<UpdaterState>()
                    .map(|s| s.auto_install())
                    .unwrap_or(false);
                if let Err(e) = window::open_updater_window(&app, auto) {
                    tracing::warn!("Failed to open updater window: {e}");
                    show_main_window(&app);
                }
            }
            Ok(false) => {
                tracing::debug!("Updater: no update available");
                show_main_window(&app);
            }
            Err(e) => {
                tracing::info!("Updater: startup check failed: {e}");
                show_main_window(&app);
            }
        }
    }));
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unwrap is acceptable in test code")]
mod tests {
    /// The `--config` override the Deck build workflow passes to `cargo tauri build`.
    fn deck_build_config() -> serde_json::Value {
        let workflow = include_str!("../../../../.github/workflows/deck-appimage.yml");
        let start = workflow.find("--config '").unwrap() + "--config '".len();
        let end = start + workflow[start..].find('\'').unwrap();
        serde_json::from_str(&workflow[start..end]).unwrap()
    }

    /// Builds of this fork have to find each other, not upstream's releases.
    /// The Mac app is published later than the Windows one, with its own list.
    #[test]
    fn updates_come_from_this_fork() {
        const RELEASE: &str = "https://github.com/Semyonic/FancyMumble/releases/latest/download/";
        for (config, list) in [
            (include_str!("../../tauri.conf.json"), "latest.json"),
            (include_str!("../../tauri.macos.conf.json"), "latest-mac.json"),
        ] {
            let config: serde_json::Value = serde_json::from_str(config).unwrap();
            let endpoints = &config["plugins"]["updater"]["endpoints"];
            assert_eq!(*endpoints, serde_json::json!([format!("{RELEASE}{list}")]));
        }
    }

    /// Spec 7: Deck builds must not offer upstream releases through the
    /// in-app updater. With no endpoints `app.updater()` fails, and the
    /// startup check only logs that.
    #[test]
    fn deck_build_has_no_update_endpoints() {
        let config = deck_build_config();
        assert_eq!(config["plugins"]["updater"]["endpoints"], serde_json::json!([]));
    }
}
