//! Compile-time platform selection via the [`PlatformHooks`] trait.
//!
//! Platform-specific code is organised into sub-folders:
//!
//! - [`linux`]    - `.desktop` integration, `WebKitGTK` / `AppImage` workarounds.
//! - [`android`]  - foreground service bridge, FCM token retrieval.
//! - [`desktop`]  - system tray icon (all desktop OSes).
//! - [`badge`]    - taskbar badge overlay and system clock detection.

pub(crate) mod badge;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(not(target_os = "android"))]
pub(crate) mod desktop;
pub(crate) mod system_audio;
pub(crate) mod window;

/// Lifecycle hooks invoked at fixed points in the application startup sequence.
///
/// Default implementations are no-ops so adding a new hook never breaks
/// platforms that do not need it.
pub trait PlatformHooks {
    /// Called as the very first line of `main()` before shared libraries load.
    fn pre_init() {}

    /// Checks for required system dependencies; logs warnings for any absent.
    fn check_dependencies() {}

    /// Sets up process-wide environment variables before GTK / Tauri starts.
    fn init() {}

    /// Returns `true` when a running instance handled the invocation and
    /// this process should exit immediately.
    fn try_single_instance() -> bool {
        false
    }

    /// Called inside Tauri's `setup` callback once the `AppHandle` is live.
    fn setup(_handle: tauri::AppHandle) {}

    /// Called on `tauri::RunEvent::Exit`.
    fn teardown() {}
}

// ----- Linux -----------------------------------------------------------------

/// Linux platform implementation.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct LinuxPlatform;

#[cfg(target_os = "linux")]
impl PlatformHooks for LinuxPlatform {
    fn pre_init() {
        linux::webview::pre_init();
    }

    fn check_dependencies() {
        linux::webview::check_dependencies();
    }

    fn init() {
        linux::webview::init_platform();
    }

    fn try_single_instance() -> bool {
        linux::desktop::try_send_quick_action()
    }

    fn setup(handle: tauri::AppHandle) {
        if !background_mode() {
            linux::desktop::install_desktop_entry();
        }
        linux::desktop::start_action_listener(handle);
    }

    fn teardown() {
        linux::desktop::cleanup_socket();
    }
}

// ----- Windows --------------------------------------------------------------

#[cfg(target_os = "windows")]
#[derive(Debug)]
/// Windows platform hooks.
pub struct WindowsPlatform;

#[cfg(target_os = "windows")]
impl PlatformHooks for WindowsPlatform {
    fn try_single_instance() -> bool {
        windows::try_forward_deep_link()
    }

    fn setup(handle: tauri::AppHandle) {
        windows::start_deep_link_listener(handle);
    }
}

// ----- No-op default (macOS, Android, …) ------------------------------------

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[derive(Debug)]
/// No-op platform hooks for non-Linux, non-Windows targets.
pub struct NoPlatform;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl PlatformHooks for NoPlatform {}

// ----- Active platform -------------------------------------------------------

#[cfg(target_os = "linux")]
type Active = LinuxPlatform;

#[cfg(target_os = "windows")]
type Active = WindowsPlatform;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
type Active = NoPlatform;

// ----- Free-function wrappers ------------------------------------------------

/// Calls [`PlatformHooks::pre_init`] for the active platform.
pub fn pre_init() {
    <Active as PlatformHooks>::pre_init();
}

/// Calls [`PlatformHooks::check_dependencies`] for the active platform.
pub fn check_dependencies() {
    <Active as PlatformHooks>::check_dependencies();
}

/// Calls [`PlatformHooks::init`] for the active platform.
pub fn init() {
    <Active as PlatformHooks>::init();
}

/// Calls [`PlatformHooks::try_single_instance`] for the active platform.
pub fn try_single_instance() -> bool {
    <Active as PlatformHooks>::try_single_instance()
}

/// Calls [`PlatformHooks::setup`] for the active platform.
pub fn setup(handle: tauri::AppHandle) {
    <Active as PlatformHooks>::setup(handle);
}

/// Calls [`PlatformHooks::teardown`] for the active platform.
pub fn teardown() {
    <Active as PlatformHooks>::teardown();
}

/// True when the app was started with `--background` (Linux only): the main
/// window is never shown and nothing takes focus. The Steam Deck service uses
/// it; every other launch behaves as before.
pub fn background_mode() -> bool {
    #[cfg(target_os = "linux")]
    {
        static BACKGROUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *BACKGROUND.get_or_init(|| has_background_flag(std::env::args()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether `args` contains the `--background` flag.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only Linux reads the flag; tests cover it everywhere")
)]
pub(crate) fn has_background_flag<I: IntoIterator<Item = String>>(args: I) -> bool {
    args.into_iter().any(|a| a == "--background")
}

#[cfg(test)]
mod tests {
    use super::has_background_flag;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn has_background_flag_detects_flag() {
        assert!(has_background_flag(args(&["app", "--background"])));
    }

    #[test]
    fn has_background_flag_ignores_other_args() {
        assert!(!has_background_flag(args(&["app", "--action", "mute"])));
        assert!(!has_background_flag(args(&["app"])));
    }
}
