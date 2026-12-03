// K2K Packet Desktop — Daily log capture.
// Writes one file per day per kind into the app data dir via the Rust
// `append_log` command. `logTo`/`logTs` are imported by other modules;
// `openLogDir` is wired to the toolbar button by app/wire.js.
function logTo(kind, line) {
  try {
    window.__TAURI_INTERNALS__.invoke("append_log", { kind: kind, text: line }).catch(function () {});
  } catch (e) {}
}
const logTs = function () { return new Date().toLocaleTimeString(); };
window.onerror = function (msg, url, line, col, err) {
  var detail = (err && err.stack) ? ("\n" + err.stack) : "";
  logTo("raw", "JS ERROR: " + msg + " at " + line + ":" + col + detail);
};
window.addEventListener("unhandledrejection", function (e) {
  logTo("raw", "JS UNHANDLED PROMISE: " + (e.reason || e));
});
function openLogDir() {
  try { window.__TAURI_INTERNALS__.invoke("open_log_dir").catch(function () {}) } catch (e) {}
}
export { logTo, logTs, openLogDir };

(function () {
  // Settings modal: click outside closes it.
  var settingsOverlay = document.getElementById("settings-overlay");
  if (settingsOverlay) settingsOverlay.onclick = function (e) { if (e.target === settingsOverlay) settingsOverlay.classList.remove("open"); };

  // NOTE: window.__TAURI__ is NOT exposed in this build (withGlobalTauri off),
  // so use the plugin:event|listen invoke path. __TAURI_INTERNALS__ is always
  // present inside Tauri.
  //
  // Daily-file capture (unproto / connected) is NOT done here any more: the
  // backend taps its own event seam (`app::daily_log`), so the logs exist with
  // no window and no tab open, and nothing is written twice. This module keeps
  // only page-level diagnostics (JS errors, above).
})();