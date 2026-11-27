// ─ K2K Packet Desktop — app layer (the one place tauri:: may appear) ─
//
// AppCore owns ONE state object (Radio + board + settings + links + an output
// sink), and `ui.rs` is the single Effect→event mapper (landed in a later
// phase). commands.rs (the current 2.4k-line god-file) becomes a stack of
// thin delegates over AppCore.
//
// `KernelOutput` for `AppHandle` (below) is where an `AppHandle` is turned
// into outward effects (events, settings access, data dir, logs).

#[cfg(feature = "desktop")]
use tauri::AppHandle;

pub mod comm;
pub mod daily_log;
pub mod out;
pub mod state;
pub mod supervisor;

pub use out::Out;

/// Direct impl on `AppHandle` so the app layer can pass `&AppHandle` anywhere
/// a `&dyn KernelOutput` is expected, and `Arc::new(app_handle.clone())` where
/// an owned output is needed — no wrapping boilerplate at call sites.
///
/// Desktop only: a headless build has no `AppHandle`, and its output sink is
/// `Out::web(sink)` (see `web.rs`).
#[cfg(feature = "desktop")]
impl crate::kernel::output::KernelOutput for AppHandle {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        // Daily-file capture happens in the backend, not the page (see
        // `app::daily_log`). Every kernel event passes through here or
        // `Out::emit`; both tap, so exactly one of them writes each line.
        crate::app::daily_log::record(event, &payload);
        tauri::Emitter::emit(self, event, payload)
            .map(|_| ())
            .unwrap_or(());
    }
    fn load_settings(&self) -> Result<Option<crate::settings::AppSettings>, String> {
        crate::settings::load_settings_from_disk()
    }
    fn data_dir(&self) -> std::path::PathBuf {
        crate::storage::data_base_static()
    }
    fn log_line(&self, msg: &str) {
        crate::commands::log_line(msg);
    }
    fn log_packet(&self, data: &[u8], kind: &str) {
        crate::commands::log_packet(data, kind);
    }
    fn refresh_bbs_setup(&self) {}
}
