// ── Tauri Command Handlers ─────────────────────────────────
//
// These are the IPC commands exposed to the frontend via Tauri's invoke().
// Each command is an async function annotated with #[tauri::command].
// See the `///` doc comment on each command for its purpose.

pub(crate) use std::sync::Arc;
pub(crate) use tokio::io::AsyncWriteExt;
pub(crate) use tokio::io::{AsyncReadExt, BufReader};
pub(crate) use tokio::sync::Mutex;

pub(crate) use crate::agw;
pub(crate) use crate::app::comm::{
    actual_pid, agw_radio_header, emit_sent_frame, fallback_frame_type, format_monitor_payload,
    format_radio_header, parse_verbose_frame_type, parse_verbose_pid, parse_verbose_via,
    session_send_state, split_after_verbose_header, store_pending_iframe, strip_agw_line_prefix,
};
pub(crate) use crate::app::state::{agw_entered, kiss_entered};
pub(crate) use crate::ax25;
pub(crate) use crate::kernel::output::KernelOutput;
pub(crate) use crate::kiss;
pub(crate) use crate::session;

// Headless builds (`--no-default-features`) link no Tauri at all. The
// `#[tauri::command]` wrappers below are desktop-window entry points — headless
// `--web` mode dispatches straight to the `*_impl` bodies (see `web.rs`), so a
// type-only stand-in keeps them compiling without GTK/WebKit. See `src/shim.rs`.
#[cfg(not(feature = "desktop"))]
pub(crate) use crate::shim as tauri;

// ── Command groups ─────────────────────────────────────────
// The command layer is split by area. The #[tauri::command] entry points stay
// in this file, next to the dispatch surface, because generate_handler!
// resolves each command's generated macro in the module that declares it.
// The bodies they call live in the area modules below.
pub(crate) mod agw_ctl;
pub(crate) mod ax25_ctl;
pub(crate) mod console_ctl;
pub(crate) mod link_ctl;
pub(crate) mod runtime;

pub use agw_ctl::*;
pub use ax25_ctl::*;
pub use console_ctl::*;
pub use link_ctl::*;
pub(crate) use runtime::*;

// ── Shared helpers ─────────────────────────────────────────
/// Hard cap on a single KISS / AGW frame we are willing to buffer from the
/// wire. AX.25 frames on 1200/9600 baud are at most a few hundred bytes, but a
/// corrupt or malicious TNC peer could declare a huge AGW data_len (u32) or
/// stream an unterminated KISS frame. This bound turns any such stream into a
/// bounded, droppable error instead of unbounded memory growth.
pub const MAX_FRAME_BYTES: usize = 65536;

/// Convert the app-layer output (`Out`: Tauri window or browser sink) into the
/// kernel's owned output handle. Arithmetic of ownership is confined here.
fn out_handle(app: &crate::app::Out) -> std::sync::Arc<dyn crate::kernel::output::KernelOutput> {
    let o: std::sync::Arc<dyn crate::kernel::output::KernelOutput> =
        std::sync::Arc::new(app.clone());
    o
}

// ── Application Log ───────────────────────────────────────

/// Hex+ASCII dump of a raw KISS frame — goes to today's raw log file.
pub(crate) fn log_packet(data: &[u8], label: &str) {
    use std::io::Write;
    let hex = ax25::fmt_raw_kiss(data);
    let ascii: String = data
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        })
        .collect();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::daily_log_path("raw"))
    {
        let _ = writeln!(
            f,
            "[{}] {}  {}\n         {}  |{}|",
            chrono::Local::now().format("%H:%M:%S%.3f"),
            label,
            hex,
            " ".repeat(label.len()),
            ascii
        );
    }
}

/// Log a plain text message to today's raw log file (timestamped).
/// Used for in-app diagnostics — view via the daily YYMMDD_raw.log files
/// in the app's data directory.
pub(crate) fn log_line(msg: &str) {
    crate::append_log(
        "raw",
        &format!("[{}] {}", chrono::Local::now().format("%H:%M:%S%.3f"), msg),
    );
}

// ── Display-string helpers ─────────────────────────────────

/// Strip the AGWPE line-number prefix ("1:Fm ..." → "Fm ...") from each
/// line of a monitor payload — TNCs prefix received lines with the
/// station line number, which is noise for display.
fn strip_agw_line_prefixes(payload: &[u8]) -> Vec<u8> {
    let as_str = String::from_utf8_lossy(payload);
    let cleaned: Vec<String> = as_str
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if let Some(colon) = trimmed.find(':') {
                if colon > 0 && colon <= 3 && trimmed[..colon].chars().all(|c| c.is_ascii_digit()) {
                    trimmed[colon + 1..].trim().to_string()
                } else {
                    trimmed.to_string()
                }
            } else {
                trimmed.to_string()
            }
        })
        .collect();
    cleaned.join("\n").into_bytes()
}

// ── TNC Reader Tasks ──────────────────────────────────────

/// Drop any existing connection to the same host:port before creating a
/// new one. Prevents duplicate beacon timers when auto-connect fires and
/// the user also clicks Connect manually.
async fn remove_connections_to(state: &session::AppState, host: &str, port: u16) {
    state
        .core
        .lock()
        .await
        .remove_connections_to(host, port)
        .await;
}

/// True when the named connection is an AGWPE (Direwolf) link.
async fn connection_is_agw(state: &session::AppState, conn_id: &str) -> bool {
    state.core.lock().await.connection_is_agw(conn_id).await
}

/// Validate a session tab index against MAX_TABS.
fn check_tab(tab: usize) -> Result<(), String> {
    if tab >= session::MAX_TABS {
        Err(format!("Tab must be 0-{}", session::MAX_TABS - 1))
    } else {
        Ok(())
    }
}

/// Remove the connection with the given id from the global list, aborting its
/// background tasks. Returns true if a connection was actually removed.
async fn remove_connection_by_id(state: &session::AppState, id: &str) -> bool {
    state.core.lock().await.remove_connection_by_id(id).await
}

// ── Beacon Timer ──────────────────────────────────────────
//
// One self-contained periodic beacon task per connection. The task polls
// settings from disk every 10 seconds and drives a small pure scheduler
// (beacon_tick), so changes to the beacon text / dest / digi string /
// interval take effect within one poll — and crucially, saving UNRELATED
// settings (unproto To/Via auto-saves, UI toggles, connect, etc.) never
// touches the timer.
//
// The previous design restarted this task on every save_settings call, and
// every restart sent an immediate beacon ~5s later. With the frontend
// auto-saving on 300ms-debounced input changes, editing a digi string made
// the beacon fire repeatedly ("went crazy re-beaconing"). Fixed by removing
// the restart coupling entirely: the task owns its schedule.

/// Lock the connection with the given id from the global list.
/// Returns None if no matching connection exists.
async fn find_client(
    state: &session::AppState,
    conn_id: &str,
) -> Option<Arc<Mutex<session::TcpClient>>> {
    state.core.lock().await.find_client(conn_id).await
}

/// What an operator disconnect actually did. Returned to the front-end so it can
/// report the truth in one round trip instead of closing the link and then
/// asking the backend again what is still up.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DisconnectReport {
    /// Ids of links that were up and are now closed.
    pub closed: Vec<String>,
    /// Links still up after teardown. Empty means the link is really down; a
    /// non-empty list means a teardown failed and the UI must not claim success.
    pub still_up: Vec<String>,
}

// ── Tauri command wrappers ─────────────────────────────────
#[allow(clippy::too_many_arguments)]
/// Connect to a KISS-over-TCP TNC at the given host:port.
///
/// Spawns:
///   - A reader task that reads KISS frames from the TNC and routes them
///     to process_incoming_frame in the session module.
///   - An optional AX.25 ID beacon (FCC Part 97 §97.119) if enabled.
///
/// The connection is stored in AppState so other commands (ax25_connect,
/// ax25_send_iframe, etc.) can find it by ID.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn kiss_connect(
    id: String,
    label: String,
    host: String,
    port: u16,
    callsign: String,
    ssid: u8,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    kiss_connect_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        id,
        label,
        host,
        port,
        callsign,
        ssid,
    )
    .await
}

/// Tear down every live TNC link and report what actually happened.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn disconnect_link(
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<DisconnectReport, String> {
    disconnect_link_impl(&state, crate::app::Out::tauri(app_handle)).await
}

#[allow(clippy::too_many_arguments)]
/// Connect to a hardware TNC over a serial port (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn connect_serial(
    id: String,
    label: String,
    device: String,
    baud: u32,
    callsign: String,
    ssid: u8,
    enter_kiss: bool,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    serial_connect_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        id,
        label,
        device,
        baud,
        callsign,
        ssid,
        enter_kiss,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
/// Connect to an OpenTNC over its USB-C serial port (Tauri command).
///
/// `mode` is the settings `openTncMode` value (`"AGWPE"` or `"KISS"`). The app
/// runs the TNC setup on connect and reverts it on disconnect.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn connect_opentnc(
    id: String,
    label: String,
    device: String,
    baud: u32,
    callsign: String,
    ssid: u8,
    mode: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    opentnc_connect_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        id,
        label,
        device,
        baud,
        callsign,
        ssid,
        mode,
    )
    .await
}

/// Enumerate serial ports for the settings dropdown (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn list_serial_ports() -> Result<Vec<serde_json::Value>, String> {
    list_serial_ports_impl()
}

/// Open the TNC command console (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_open(
    device: String,
    baud: u32,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    tnc_console_open_impl(&state, crate::app::Out::tauri(app_handle), device, baud).await
}

/// Send a command line to the TNC console (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_send(line: String) -> Result<String, String> {
    tnc_console_send_impl(line).await
}

/// Send the TNC's command character (Ctrl-C) with no terminator (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_ctrl_c() -> Result<(), String> {
    tnc_console_ctrl_c_impl().await
}

/// Write raw bytes to the TNC console — the terminal's normal write path
/// (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_write(text: String) -> Result<(), String> {
    tnc_console_write_impl(text).await
}

/// Close the TNC console (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_close(enter_kiss: bool) -> Result<String, String> {
    tnc_console_close_impl(enter_kiss).await
}

/// Device path if a console session is open, else null (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_status() -> Option<String> {
    crate::link::console::status().await
}

// ── AX.25 Connect (SABM) ────────────────────────────────

/// Initiate an AX.25 connected-mode session by sending a SABM frame.
///
/// The frontend sends this when the user types ":c CALLSIGN" in the compose box.
/// Sets the session state to AwaitingConnect and sends the SABM.
/// The session moves to Connected when a UA is received back (handled in session.rs).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn ax25_connect(
    conn_id: String,
    tab: usize,
    remote: String,
    remote_ssid: u8,
    via: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ax25_connect_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        tab,
        remote,
        remote_ssid,
        via,
    )
    .await
}

/// Send an I-frame (Information frame) on an established connected-mode session.
///
/// Handles:
///   - Converting \n to \r (linpac line-termination convention)
///   - Appending \r if not already present
///   - Building the I-frame with current N(S)/N(R)
///   - Spawning a T1 retransmission timer (up to N2 retries)
///
/// The T1 retry task runs in the background and handles automatic
/// retransmission if no ACK is received within T1_MS milliseconds.
/// On N2_MAX failures, the session is disconnected.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn ax25_send_iframe(
    conn_id: String,
    tab: usize,
    text: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ax25_send_iframe_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        tab,
        text,
    )
    .await
}

/// Tear down an AX.25 connected-mode session by sending a DISC frame.
///
/// If the session is Connected, sends DISC and transitions to AwaitingDisconnect.
/// If the session is AwaitingConnect (never established), transitions directly
/// to Disconnected without sending anything.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn ax25_disconnect(
    conn_id: String,
    tab: usize,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ax25_disconnect_impl(&state, crate::app::Out::tauri(app_handle), conn_id, tab).await
}

/// Send a UI (Unnumbered Information) frame — connectionless data.
///
/// UI frames are used for APRS, beacons, and other broadcast-style
/// transmissions that don't require a connected session.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn ax25_send_ui(
    conn_id: String,
    dest: String,
    dest_ssid: u8,
    text: String,
    via: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ax25_send_ui_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        dest,
        dest_ssid,
        text,
        via,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
/// Connect to an AGWPE server and register our callsign.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn agw_connect(
    id: String,
    label: String,
    host: String,
    port: u16,
    callsign: String,
    ssid: u8,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    agw_connect_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        id,
        label,
        host,
        port,
        callsign,
        ssid,
    )
    .await
}

/// Append a line to today's log file of the given kind. Kinds are
/// whitelisted so the frontend can never write outside the log dir.
#[cfg_attr(feature = "desktop", tauri::command)]
pub fn append_log(kind: String, text: String) -> Result<(), String> {
    if !matches!(
        kind.as_str(),
        "raw" | "unproto" | "connected" | "admin" | "settings"
    ) {
        return Err("Unknown log kind".to_string());
    }
    crate::append_log(&kind, &text);
    Ok(())
}

/// Open the app's log folder in the system file manager.
#[cfg_attr(feature = "desktop", tauri::command)]
pub fn open_log_dir() -> Result<(), String> {
    let dir = crate::LOG_DIR
        .get()
        .ok_or_else(|| "Log dir not initialized".to_string())?;
    opener::open(dir).map_err(|e| format!("Cannot open log folder: {e}"))
}

// ── PBBS Admin Console ─────────────────────────────────────
//
// A LOCAL, no-RF administration console for the message board. The admin
// session is a plain BBS engine session (bbs::BbsSession) with NO link
// layer — commands run straight against the shared store via handle_line,
// exactly like an RF user's input, but nothing touches the radio. The
// session identifies as the station callsign, which is always a sysop
// (see BbsConfig::from_app_settings), so delete/pin work and privacy mode
// never hides mail from the local admin.

/// Open the admin console: ALWAYS starts a fresh session (like the Clear
/// button) — banner + message list + prompt, no preserved state from a
/// previous visit. Local only, nothing goes over RF.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn pbbs_admin_open(
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<PbbsAdminView, String> {
    pbbs_admin_open_impl(&state, crate::app::Out::tauri(app_handle)).await
}

/// Send one line to the local admin session. Returns the reply lines and
/// the prompt when the session is back at the command menu. `hangup: true`
/// means B(ye) — the session resets and the frontend closes the overlay.
/// Nothing here goes over RF.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn pbbs_admin_send(
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
    line: String,
) -> Result<PbbsAdminView, String> {
    pbbs_admin_send_impl(&state, crate::app::Out::tauri(app_handle), line).await
}

/// Live count of connected message-board users, for the PBBS badge.
/// Sums occupied slots in the shared board `server_sessions` pool across the
/// active connection(s) — 0..=MAX_BBS_SESSIONS. Read-only: does not touch the
/// kernel, so it reflects the same slots the keepalive/recovery timers free.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn pbbs_users(state: tauri::State<'_, session::AppState>) -> Result<PbbsUsers, String> {
    pbbs_users_impl(&state).await
}

/// Initiate AX.25 connection via AGWPE.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn agw_ax25_connect(
    conn_id: String,
    tab: usize,
    remote: String,
    remote_ssid: u8,
    via: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    agw_ax25_connect_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        tab,
        remote,
        remote_ssid,
        via,
    )
    .await
}

/// Send data on established AGW session.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn agw_send_data(
    conn_id: String,
    tab: usize,
    text: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    agw_send_data_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        tab,
        text,
    )
    .await
}

/// Disconnect an AGW session.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn agw_disconnect(
    conn_id: String,
    tab: usize,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    agw_disconnect_impl(&state, crate::app::Out::tauri(app_handle), conn_id, tab).await
}

/// Send unproto (UI) frame via AGWPE.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn agw_send_ui(
    conn_id: String,
    dest: String,
    dest_ssid: u8,
    text: String,
    via: String,
    state: tauri::State<'_, session::AppState>,
    _app_handle: tauri::AppHandle,
) -> Result<(), String> {
    agw_send_ui_impl(
        &state,
        crate::app::Out::tauri(_app_handle),
        conn_id,
        dest,
        dest_ssid,
        text,
        via,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
/// Connect to a KISS or AGWPE server. Set `protocol` to your desired mode.
/// Call this instead of `kiss_connect` or `agw_connect` for new code.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn connect_to_server(
    id: String,
    label: String,
    host: String,
    port: u16,
    callsign: String,
    ssid: u8,
    protocol: session::Protocol,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    connect_to_server_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        id,
        label,
        host,
        port,
        callsign,
        ssid,
        protocol,
    )
    .await
}

/// Live connection list for a front-end that opened after the link came up.
///
/// The page is a viewer: the backend dials, so a freshly loaded window/tab has
/// no connection id of its own. This returns the same shape the browser
/// `/api/state` endpoint serves, through the normal command seam, so desktop
/// and `--web` render identical status.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn connection_snapshot(
    state: tauri::State<'_, session::AppState>,
) -> Result<serde_json::Value, String> {
    connection_snapshot_impl(&state).await
}

/// Initiate an AX.25 connected-mode session. Dispatches to KISS or AGW based on the connection's protocol.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn connect_session(
    conn_id: String,
    tab: usize,
    remote: String,
    remote_ssid: u8,
    via: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    connect_session_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        tab,
        remote,
        remote_ssid,
        via,
    )
    .await
}

/// Send connected-mode data. Dispatches to I-frame or AGW data based on protocol.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn send_connected_data(
    conn_id: String,
    tab: usize,
    text: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    send_connected_data_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        tab,
        text,
    )
    .await
}

/// Send a UI (unproto) frame. Dispatches to KISS or AGW based on protocol.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn send_ui_frame(
    conn_id: String,
    dest: String,
    dest_ssid: u8,
    text: String,
    via: String,
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    send_ui_frame_impl(
        &state,
        crate::app::Out::tauri(app_handle),
        conn_id,
        dest,
        dest_ssid,
        text,
        via,
    )
    .await
}

/// Reset the admin session to a fresh one and return the full main menu
/// (banner + message list + prompt) — the Clear button's "reload the
/// main menu" behavior. Local only, nothing goes over RF.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn pbbs_admin_reset(
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<PbbsAdminView, String> {
    pbbs_admin_reset_impl(&state, crate::app::Out::tauri(app_handle)).await
}

// ── The command surface ────────────────────────────────────
// One table, two transports. The desktop window registers these through
// Tauri's generate_handler! in lib.rs; the headless server dispatches the same
// names in web.rs. Both lists are hand-written (Tauri needs literal idents),
// so this table is the reference they are tested against: a command added to
// one transport and not the other fails the test at the bottom of this file.
#[cfg_attr(not(test), allow(dead_code))]
pub const COMMAND_SURFACE: &[&str] = &[
    // commands/ — link, sessions, consoles
    "commands::kiss_connect",
    "commands::disconnect_link",
    "commands::connect_serial",
    "commands::connect_opentnc",
    "commands::list_serial_ports",
    "commands::tnc_console_open",
    "commands::tnc_console_send",
    "commands::tnc_console_ctrl_c",
    "commands::tnc_console_write",
    "commands::tnc_console_close",
    "commands::tnc_console_status",
    "commands::ax25_connect",
    "commands::ax25_send_iframe",
    "commands::ax25_disconnect",
    "commands::ax25_send_ui",
    "commands::agw_connect",
    "commands::agw_disconnect",
    "commands::agw_send_data",
    "commands::agw_send_ui",
    "commands::agw_ax25_connect",
    "commands::append_log",
    "commands::open_log_dir",
    "commands::pbbs_admin_open",
    "commands::pbbs_admin_send",
    "commands::pbbs_admin_reset",
    "commands::pbbs_users",
    "commands::connect_to_server",
    "commands::connection_snapshot",
    "commands::connect_session",
    "commands::send_connected_data",
    "commands::send_ui_frame",
    // settings.rs and history.rs expose their own commands
    "settings::save_settings",
    "settings::load_settings",
    "settings::reset_settings",
    "settings::save_window_state",
    "history::save_history",
    "history::load_history",
    "history::clear_history",
    "history::remove_history",
];

#[cfg(test)]
mod surface_tests {
    use super::COMMAND_SURFACE;
    use std::collections::BTreeSet;

    fn bare(name: &str) -> &str {
        name.rsplit("::").next().unwrap_or(name)
    }

    /// Every command registered with Tauri must also be dispatched by the
    /// headless server, and vice versa. Drift between the two tables is the
    /// bug class this test exists for.
    #[test]
    fn both_transports_dispatch_the_same_commands() {
        let registry: BTreeSet<&str> = COMMAND_SURFACE.iter().map(|c| bare(c)).collect();

        let lib = include_str!("../lib.rs");
        let block = lib
            .split("generate_handler![")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .expect("generate_handler! block in lib.rs");
        let tauri: BTreeSet<&str> = block
            .split(',')
            .map(|s| s.trim())
            .filter(|s| s.contains("::"))
            .map(|s| s.rsplit("::").next().unwrap())
            .collect();

        let web_src = include_str!("../web.rs");
        let mut web: BTreeSet<&str> = BTreeSet::new();
        for line in web_src.lines() {
            let mut l = line.trim();
            // Table rows are shaped `linked "name" => …` (also `plain`/`sync`,
            // any spacing); the few hand-written arms start with the quote.
            for kw in ["linked", "plain", "sync"] {
                if let Some(rest) = l.strip_prefix(kw) {
                    let rest = rest.trim_start();
                    if rest.starts_with('"') {
                        l = rest;
                        break;
                    }
                }
            }
            if let Some(rest) = l.strip_prefix('"') {
                if let Some(name) = rest.split('"').next() {
                    if rest.contains("=>")
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        web.insert(name);
                    }
                }
            }
        }
        // Static-asset arms are not commands.
        for asset in [
            "css", "gif", "html", "ico", "jpeg", "jpg", "js", "json", "mjs", "png", "svg", "ttf",
            "web_info", "woff", "woff2",
        ] {
            web.remove(asset);
        }

        let missing_in_tauri: Vec<&&str> = registry.difference(&tauri).collect();
        let missing_in_web: Vec<&&str> = registry.difference(&web).collect();
        let extra_in_web: Vec<&&str> = web.difference(&registry).collect();
        assert!(
            missing_in_tauri.is_empty() && missing_in_web.is_empty() && extra_in_web.is_empty(),
            "command surface drifted:\n  not registered with Tauri: {missing_in_tauri:?}\n  not dispatched by web.rs: {missing_in_web:?}\n  dispatched by web.rs but not in the table: {extra_in_web:?}"
        );
    }
}
