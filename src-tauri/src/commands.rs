// ── Tauri Command Handlers ─────────────────────────────────
//
// These are the IPC commands exposed to the frontend via Tauri's invoke().
// Each command is an async function annotated with #[tauri::command].
// See the `///` doc comment on each command for its purpose.

use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::sync::Mutex;

use crate::agw;
use crate::app::comm::{
    actual_pid, agw_radio_header, emit_sent_frame, fallback_frame_type, format_monitor_payload,
    format_radio_header, parse_verbose_frame_type, parse_verbose_pid, parse_verbose_via,
    session_send_state, split_after_verbose_header, store_pending_iframe, strip_agw_line_prefix,
};
use crate::app::state::kiss_entered;
use crate::ax25;
use crate::kernel::output::KernelOutput;
use crate::kiss;
use crate::session;

// Headless builds (`--no-default-features`) link no Tauri at all. The
// `#[tauri::command]` wrappers below are desktop-window entry points — headless
// `--web` mode dispatches straight to the `*_impl` bodies (see `web.rs`), so a
// type-only stand-in keeps them compiling without GTK/WebKit. See `src/shim.rs`.
#[cfg(not(feature = "desktop"))]
use crate::shim as tauri;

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
    let hex = ax25::fmt_raw_kiss(&data);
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

/// Format a digipeater via path: `"via CALL CALL"` or `""` when empty.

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

/// Common handling for a read failure: count strikes, and after 3
/// consecutive failures mark the connection dead, notify the frontend,
/// and return true so the reader loop can exit. Otherwise sleep briefly
/// to ride through network blips (WiFi re-association, router reboot).
async fn handle_read_failure(
    client: &Arc<Mutex<session::TcpClient>>,
    app_handle: &crate::app::Out,
    conn_id: &str,
    read_failures: &mut u32,
) -> bool {
    *read_failures += 1;
    if *read_failures >= 3 {
        let mut c = client.lock().await;
        c.info.connected = false;
        let _ = app_handle.emit("tnc-disconnected", serde_json::json!({ "id": conn_id }));
        true
    } else {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        false
    }
}

/// Spawn the KISS reader task: reads raw bytes from the TNC stream,
/// reassembles KISS frames (delimited by FEND bytes), unescapes them,
/// strips the command byte, and feeds each AX.25 payload to the state
/// machine.
fn spawn_kiss_reader(
    reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    client: Arc<Mutex<session::TcpClient>>,
    app_handle: crate::app::Out,
    conn_id: String,
) -> tokio::task::JoinHandle<()> {
    let out = out_handle(&app_handle);
    tokio::spawn(async move {
        let mut buf_reader = BufReader::new(reader);
        let mut frame_buf = Vec::new();
        let mut in_frame = false;
        let mut read_failures: u32 = 0;

        loop {
            let mut byte = [0u8; 1];
            match buf_reader.read_exact(&mut byte).await {
                Ok(_) => {
                    read_failures = 0; // Reset on successful read
                    let b = byte[0];
                    if b == kiss::FEND {
                        // FEND marks both the start AND end of a KISS frame.
                        // We only process when we have both a start and some data.
                        if in_frame && !frame_buf.is_empty() {
                            // Guard against an unterminated / over-sized frame
                            // (a peer that streams data without ever closing it,
                            // or a frame beyond any plausible AX.25 size). Drop
                            // the whole frame rather than growing unboundedly.
                            if frame_buf.len() <= MAX_FRAME_BYTES {
                                let unescaped = kiss::kiss_unescape(&frame_buf);
                                if unescaped.len() > 1 {
                                    // First byte is the KISS command/port byte
                                    let payload = &unescaped[1..];
                                    log_packet(&unescaped, "KISS RX");
                                    session::process_incoming_frame(payload, &client, &out).await;
                                }
                            }
                            frame_buf.clear();
                        } else if in_frame {
                            // An empty FEND closes an empty frame — drop it.
                            frame_buf.clear();
                        }
                        in_frame = true;
                    } else if in_frame {
                        frame_buf.push(b);
                        // Hard guard: if a peer streams long past a plausible
                        // frame size without a closing FEND, stop accumulating
                        // (stay in-frame so we resync on the next FEND).
                        if frame_buf.len() > MAX_FRAME_BYTES {
                            frame_buf.truncate(MAX_FRAME_BYTES);
                        }
                    }
                }
                Err(_) => {
                    if handle_read_failure(&client, &app_handle, &conn_id, &mut read_failures).await
                    {
                        break;
                    }
                }
            }
        }
    })
}

/// Spawn the AGW reader task: buffers incoming bytes, parses AGWPE
/// frames out of the stream, and routes each to the frame handlers.
fn spawn_agw_reader(
    reader: tokio::net::tcp::OwnedReadHalf,
    client: Arc<Mutex<session::TcpClient>>,
    app_handle: crate::app::Out,
    conn_id: String,
    my_call: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf_reader = BufReader::new(reader);
        let mut buf = [0u8; 4096];
        let mut accum = Vec::new();
        let mut tab_map: Vec<agw::TabMapping> = Vec::new();

        // NOTE: Burst coalescing is handled by the frontend (200ms debounce timer),
        // so no backend-side rx_buffers are needed for AGW.
        let mut read_failures: u32 = 0;
        loop {
            match buf_reader.read(&mut buf).await {
                Ok(0) => {
                    // Zero bytes means EOF (other end closed cleanly).
                    // Still retry briefly in case it's a transient issue.
                    if handle_read_failure(&client, &app_handle, &conn_id, &mut read_failures).await
                    {
                        break;
                    }
                }
                Ok(n) => {
                    read_failures = 0; // Reset on successful read
                    accum.extend_from_slice(&buf[..n]);
                    // Hard cap: a peer-controlled AGW data_len (full u32 range)
                    // must not drive unbounded buffering. If a frame declares a
                    // length beyond MAX_FRAME_BYTES, drain into the void so the
                    // stream stays byte-synced instead of growing accum forever.
                    let mut dropped = false;
                    if accum.len() > MAX_FRAME_BYTES * 2 {
                        accum.truncate(MAX_FRAME_BYTES);
                        dropped = true;
                    }
                    loop {
                        if accum.len() < agw::AGW_HEADER_SIZE {
                            break;
                        }
                        if let Some(frame) = agw::parse_frame(&accum) {
                            let declared = frame.data_len as usize;
                            if declared > MAX_FRAME_BYTES {
                                // Impossible frame — skip past the header and
                                // keep scanning for the next plausible frame.
                                accum.remove(0);
                                continue;
                            }
                            let total = agw::AGW_HEADER_SIZE + declared;
                            if accum.len() < total {
                                break;
                            }
                            log_packet(&accum[..total], "AGW RX");

                            route_agw_frame(&frame, &client, &app_handle, &my_call, &mut tab_map)
                                .await;

                            accum.drain(0..total);
                        } else {
                            accum.remove(0);
                        }
                    }
                    let _ = dropped;
                }
                Err(_) => {
                    if handle_read_failure(&client, &app_handle, &conn_id, &mut read_failures).await
                    {
                        break;
                    }
                }
            }
        }
    })
}

// ── Connection teardown helpers ───────────────────────────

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

/// Lock the connection with the given id from the global list.
/// Returns None if no matching connection exists.
async fn find_client(
    state: &session::AppState,
    conn_id: &str,
) -> Option<Arc<Mutex<session::TcpClient>>> {
    state.core.lock().await.find_client(conn_id).await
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

/// Scheduler state for one beacon task. Pure and unit-testable.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BeaconSched {
    /// When the next beacon is due (epoch ms). None = not scheduled.
    pub next_send_at_ms: Option<u64>,
    /// Snapshot of (text, dest, via) the schedule is based on.
    pub last_cfg: Option<(String, String, String)>,
    /// Snapshot of the interval (seconds) the schedule is based on.
    pub last_interval_secs: u64,
}

impl Default for BeaconSched {
    fn default() -> Self {
        BeaconSched {
            next_send_at_ms: None,
            last_cfg: None,
            last_interval_secs: 0,
        }
    }
}

/// One poll tick of the beacon scheduler. Pure: given the wall-clock time
/// and the current settings snapshot, decide whether a beacon is due now
/// and what the next schedule looks like.
///
/// Rules:
/// - Not configured (disabled / missing text / missing dest) → not scheduled.
/// - Fresh enable (was not scheduled) → send ~5s from now (verification).
/// - Text / dest / via changed → send ~5s from now (hear the edit), then
///   cadence continues at the current interval.
/// - Interval changed only → reset the countdown to the new interval (no
///   surprise early beacon).
/// - Nothing changed → schedule untouched (the core fix: unrelated settings
///   saves can never reset or trigger the beacon).
pub(crate) fn beacon_tick(
    now_ms: u64,
    configured: bool,
    text: &str,
    dest: &str,
    via: &str,
    interval_secs: u64,
    st: &BeaconSched,
) -> (BeaconSched, bool) {
    if !configured {
        return (BeaconSched::default(), false);
    }
    let cfg = (text.to_string(), dest.to_string(), via.to_string());
    let mut next = st.next_send_at_ms;
    if st.last_cfg.is_none() {
        // Fresh enable: first beacon shortly so the user hears it on air.
        next = Some(now_ms + 5_000);
    } else {
        let text_changed = st.last_cfg.as_ref() != Some(&cfg);
        let interval_changed = st.last_interval_secs != interval_secs;
        if text_changed {
            // One verification beacon; the (possibly new) interval governs
            // the cadence after it.
            next = Some(now_ms + 5_000);
        } else if interval_changed {
            // No early beacon — restart the countdown at the new interval.
            next = Some(now_ms + interval_secs * 1000);
        }
        // else: nothing changed → schedule untouched.
    }
    let mut sched = BeaconSched {
        next_send_at_ms: next,
        last_cfg: Some(cfg),
        last_interval_secs: interval_secs,
    };
    let mut send_now = false;
    if let Some(t) = next {
        if now_ms >= t {
            send_now = true;
            sched.next_send_at_ms = Some(now_ms + interval_secs * 1000);
        }
    }
    (sched, send_now)
}

/// Spawn a periodic beacon timer for a connection.
///
/// Polls settings from disk every 10s; sends a beacon only when the
/// scheduler says it is due. KISS builds a raw AX.25 UI frame; AGW builds
/// an AGW unproto frame. The task exits when the connection drops.
pub(crate) fn spawn_beacon(
    client_arc: Arc<Mutex<session::TcpClient>>,
    app_handle: crate::app::Out,
    is_agw: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // ── Helper: send one beacon frame ─────────────────────────────
        async fn send_one_beacon(
            client: &mut crate::session::TcpClient,
            settings: &crate::settings::AppSettings,
            is_agw: bool,
            app_handle: &crate::app::Out,
        ) -> Result<(), String> {
            let digis = crate::session::parse_via(&settings.beacon_via);
            if is_agw {
                let agw_frame = if digis.is_empty() {
                    crate::agw::build_unproto(
                        0,
                        &client.callsign,
                        client.ssid,
                        &settings.beacon_dest,
                        0,
                        settings.beacon.trim().as_bytes(),
                    )
                } else {
                    crate::agw::build_unproto_via(
                        0,
                        &client.callsign,
                        client.ssid,
                        &settings.beacon_dest,
                        0,
                        &digis,
                        settings.beacon.trim().as_bytes(),
                    )
                };
                if let Some(w) = &mut client.stream {
                    w.write_all(&agw_frame)
                        .await
                        .map_err(|e| format!("AGW beacon write: {}", e))?;
                } else {
                    return Err("Not connected to TNC".to_string());
                }
            } else {
                let ui = crate::ax25::build_ui(
                    &settings.beacon_dest,
                    0,
                    &client.callsign,
                    client.ssid,
                    settings.beacon.trim().as_bytes(),
                    &digis,
                );
                crate::kiss::send_kiss(client, &ui).await?;

                // Emit unproto frame so the beacon appears in the UI panel
                emit_sent_frame(
                    app_handle,
                    &client.callsign,
                    client.ssid,
                    &settings.beacon_dest,
                    0,
                    &digis,
                    "UI+",
                    "pid=F0(Text)",
                    settings.beacon.trim(),
                    "UI+",
                    settings.beacon.trim().len(),
                    &ui,
                );
            }
            Ok(())
        }

        const POLL_MS: u64 = 10_000;
        let mut sched = BeaconSched::default();
        loop {
            // A down link is a pause, not the end: the beacon task belongs to
            // the process, not to a window. `abort_client_tasks` stops it for
            // real when the connection itself is removed.
            let link_up = client_arc.lock().await.info.connected;
            if link_up {
                let settings = crate::settings::load_settings_or_default();
                let configured = crate::settings::beacon_configured(&settings);
                let interval_secs = (settings.beacon_interval.max(1) * 60) as u64;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let (new_sched, send_now) = beacon_tick(
                    now_ms,
                    configured,
                    settings.beacon.trim(),
                    &settings.beacon_dest,
                    &settings.beacon_via,
                    interval_secs,
                    &sched,
                );
                // The schedule is only advanced while the link is up, so an
                // interval that came due during an outage fires on the first
                // tick after reconnect instead of being silently swallowed.
                sched = new_sched;
                if send_now {
                    let mut c = client_arc.lock().await;
                    if c.info.connected {
                        if let Err(e) =
                            send_one_beacon(&mut c, &settings, is_agw, &app_handle).await
                        {
                            log_line(&format!("Beacon send failed: {}", e));
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_MS)).await;
        }
    })
}

// ── KISS Connect ─────────────────────────────────────────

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

pub async fn kiss_connect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
    label: String,
    host: String,
    port: u16,
    callsign: String,
    ssid: u8,
) -> Result<(), String> {
    let addr = format!("{}:{}", host, port);

    // An explicit connect (button, API or the backend supervisor) lifts the
    // "operator disconnected on purpose" latch.
    state.set_autoconnect_suppressed(false).await;

    // Drop any existing connection to the same host:port first (see
    // remove_connections_to) — prevents duplicate beacon timers when
    // auto-connect fires and the user also clicks Connect manually.
    remove_connections_to(state, &host, port).await;

    let (reader, writer, timing) = crate::app::comm::open_tcp_stream(&addr, &app_handle).await?;

    // Build the client struct with 4 empty sessions (C1–C4)
    let client = session::TcpClient::new(
        id.clone(),
        label,
        host,
        port,
        session::Protocol::KISS,
        session::ClientStream::Tcp(writer),
        callsign,
        ssid,
        &out_handle(&app_handle),
        timing,
    );

    let client_arc = Arc::new(Mutex::new(client));

    // ── Start KISS reader task ──
    // Reassembles FEND-delimited frames from the TNC stream and feeds
    // each AX.25 payload to the state machine (see spawn_kiss_reader).
    let reader_handle =
        spawn_kiss_reader(reader, client_arc.clone(), app_handle.clone(), id.clone());

    // Phase 3: attach the live transport adapter so outbound KISS TX routes
    // through the `Link` seam (framed byte-identically). The TCP stream is
    // already up, so the adapter is marked connected to its endpoint here.
    {
        let mut c = client_arc.lock().await;
        let mut link = crate::link::kiss::KissLink::new();
        // Mark the adapter connected to the client's own stored endpoint
        // (host/port were already moved into TcpClient::new).
        let _ = crate::link::Link::connect(&mut link, &c.info.host, c.info.port);
        c.link = Some(Box::new(link));
    }

    // Store the reader handle and mark as connected
    {
        let mut c = client_arc.lock().await;
        c.reader_handle = Some(reader_handle);
        c.info.connected = true;

        // ── Send KISS TNC parameters (TXDELAY, P, SlotTime) ──
        // These three settings were previously saved but never applied to the
        // TNC. Send them now that the link is up so they actually take effect.
        let _ = kiss::send_kiss_command(&mut c, kiss::CMD_TXDELAY, timing.txdelay).await;
        let _ = kiss::send_kiss_command(&mut c, kiss::CMD_P, timing.p).await;
        let _ = kiss::send_kiss_command(&mut c, kiss::CMD_SLOT_TIME, timing.slot_time).await;
    }

    // Register the connection in global state
    finish_connect(state, &app_handle, id, client_arc).await
}

/// Shared tail of every KISS-derived connect (TCP or serial): register the
/// client, start the beacon timer, tell the frontend. The transports differ
/// only in how the byte stream is opened, so this lives in exactly one place.
async fn finish_connect(
    state: &session::AppState,
    app_handle: &crate::app::Out,
    id: String,
    client_arc: Arc<Mutex<session::TcpClient>>,
) -> Result<(), String> {
    {
        let mut core = state.core.lock().await;
        let conns = &mut core.connections;
        conns.push(client_arc.clone());
    }

    // Start beacon timer if enabled in settings (reads settings from disk
    // each cycle so changes take effect without reconnect).
    {
        let beacon_arc = client_arc.clone();
        let beacon_ah = app_handle.clone();
        let handle = spawn_beacon(beacon_arc, beacon_ah, false);
        let mut c = client_arc.lock().await;
        c.beacon_handle = Some(handle);
    }

    // Notify frontend
    let _ = app_handle.emit("tnc-connected", serde_json::json!({ "id": id }));

    Ok(())
}

// ── Serial KISS (local hardware TNC) ─────────────────────

/// Connection ids whose session actually put the TNC into KISS.
///
/// Connect to a hardware TNC on a serial port and speak KISS to it.
///
/// `enter_kiss` runs the TNC setup script first (the padded `KISS_EXIT` frame,
/// then `INTFACE KISS` + `RESET`), which is what a Kantronics/Kenwood TNC needs
/// before it will accept binary KISS frames. With it off, the port is opened
/// and read raw — for a TNC already sitting in KISS.
pub async fn serial_connect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
    label: String,
    device: String,
    baud: u32,
    callsign: String,
    ssid: u8,
    enter_kiss: bool,
) -> Result<(), String> {
    // A console session holds the port with its own reader; opening a KISS
    // stream on the same device would have both readers stealing bytes.
    if let Some(open_on) = crate::link::console::status().await {
        if open_on == device {
            return Err(format!(
                "The TNC console is open on {device} — close it before connecting"
            ));
        }
    }

    // Same-endpoint guard as the TCP path: a serial device is identified by
    // its path, so baud 0 is never used for de-duplication.
    remove_connections_to(state, &device, 0).await;

    // Explicit connect: clear the supervisor's "left down on purpose" latch.
    state.set_autoconnect_suppressed(false).await;

    let (mut writer, mut reader) = crate::link::serial::open(&crate::link::serial::SerialConfig {
        path: device.clone(),
        baud,
    })?;

    if enter_kiss {
        crate::link::serial::enter_kiss(&mut writer, &mut reader).await?;
        if let Ok(mut set) = kiss_entered().lock() {
            set.insert(id.clone());
        }
    }

    let out = out_handle(&app_handle);
    let timing = session::KissTiming::from_settings_or_default(out.as_ref());

    let client = session::TcpClient::new(
        id.clone(),
        label,
        device,
        0,
        session::Protocol::SERIAL,
        session::ClientStream::Serial(writer),
        callsign,
        ssid,
        &out,
        timing,
    );

    let client_arc = Arc::new(Mutex::new(client));

    // The reader task is transport-agnostic; it just sees an AsyncRead.
    let reader_handle =
        spawn_kiss_reader(reader, client_arc.clone(), app_handle.clone(), id.clone());

    {
        let mut c = client_arc.lock().await;
        let mut link = crate::link::kiss::KissLink::new();
        let _ = crate::link::Link::connect(&mut link, &c.info.host, c.info.port);
        c.link = Some(Box::new(link));
        c.reader_handle = Some(reader_handle);
        c.info.connected = true;

        // Apply the saved TNC parameters now that the link is up.
        let _ = kiss::send_kiss_command(&mut c, kiss::CMD_TXDELAY, timing.txdelay).await;
        let _ = kiss::send_kiss_command(&mut c, kiss::CMD_P, timing.p).await;
        let _ = kiss::send_kiss_command(&mut c, kiss::CMD_SLOT_TIME, timing.slot_time).await;
    }

    finish_connect(state, &app_handle, id, client_arc).await
}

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

/// Enumerate serial ports for the settings dropdown (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn list_serial_ports() -> Result<Vec<serde_json::Value>, String> {
    list_serial_ports_impl()
}

/// Port list as `{ port, description }` — description is empty when the OS or
/// adapter does not report one.
pub fn list_serial_ports_impl() -> Result<Vec<serde_json::Value>, String> {
    Ok(crate::link::serial::list_ports()
        .into_iter()
        .map(|(port, description)| serde_json::json!({ "port": port, "description": description }))
        .collect())
}

// ── TNC command console (ASCII, terminal mode) ──────────

/// True when a live KISS connection owns this device path.
///
/// Two readers on one tty silently steal each other's bytes: the KISS reader
/// would eat the console's replies and the console would eat inbound frames.
/// Both directions of that mistake look like "the TNC is dead", so it is
/// refused up front instead.
async fn serial_device_in_use(state: &session::AppState, device: &str) -> bool {
    let clients = {
        let core = state.core.lock().await;
        core.connections.clone()
    };
    for arc in clients {
        let c = arc.lock().await;
        if matches!(c.protocol, session::Protocol::SERIAL) && c.info.host == device {
            return true;
        }
    }
    false
}

/// Open a command console on a serial TNC and return the text the TNC produced
/// on the way to its prompt (banner + `cmd:`).
pub async fn tnc_console_open_impl(
    state: &session::AppState,
    device: String,
    baud: u32,
) -> Result<String, String> {
    if serial_device_in_use(state, &device).await {
        return Err(format!(
            "{device} is in use by a KISS connection — disconnect it before opening the TNC console"
        ));
    }
    crate::link::console::open_path(&device, baud).await
}

/// Send one command line to the TNC console and return its reply.
pub async fn tnc_console_send_impl(line: String) -> Result<String, String> {
    if line.trim().is_empty() {
        return Ok(String::new());
    }
    crate::link::console::send_line(&line).await
}

/// Close the console. With `enter_kiss`, the TNC is put back into KISS first.
pub async fn tnc_console_close_impl(enter_kiss: bool) -> Result<String, String> {
    crate::link::console::close(enter_kiss).await
}

/// Open the TNC command console (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_open(
    device: String,
    baud: u32,
    state: tauri::State<'_, session::AppState>,
) -> Result<String, String> {
    tnc_console_open_impl(&state, device, baud).await
}

/// Send a command line to the TNC console (Tauri command).
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn tnc_console_send(line: String) -> Result<String, String> {
    tnc_console_send_impl(line).await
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

pub async fn ax25_connect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
    remote: String,
    remote_ssid: u8,
    via: String,
) -> Result<(), String> {
    check_tab(tab)?;

    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;

    // Parse digipeater path: split on spaces/commas, uppercase, strip empty
    // (uses shared helper from session.rs — shared with AX.25 connect path)
    let digis: Vec<String> = session::parse_via(&via);

    let my_call = c.callsign.clone();
    let my_ssid = c.ssid;

    // Set session state to AwaitingConnect
    {
        let session = &mut c.info.sessions[tab];
        session.state = session::Ax25ConnState::AwaitingConnect;
        session.remote = remote.to_uppercase();
        session.remote_ssid = remote_ssid;
        session.digis = digis.clone();
        session.reset();
    }

    // Send SABM
    let sabm = ax25::build_sabm(&remote, remote_ssid, &my_call, my_ssid, &digis);
    kiss::send_kiss(&mut c, &sabm).await?;

    // Emit sent SABM to the Unproto monitor panel
    emit_sent_frame(
        &app_handle,
        &my_call,
        my_ssid,
        &remote,
        remote_ssid,
        &digis,
        "SABM+",
        "",
        "",
        "SABM+",
        0,
        &sabm,
    );

    // Notify frontend that we're connecting
    if !c.info.sessions[tab].invisible {
        let _ = app_handle.emit(
            "session-connecting",
            serde_json::json!({
                "tab": tab,
                "remote": remote,
                "remote_ssid": remote_ssid,
            }),
        );
    }

    // Spawn T1 retry for SABM — resends SABM if no UA arrives
    let sabm_handle = spawn_connect_retry(
        RetryTarget::Sabm,
        client_arc.clone(),
        session::SessionLoc::Tab(tab),
        out_handle(&app_handle),
    );
    c.info.sessions[tab].sabm_handle = Some(sabm_handle);

    return Ok(());
}

// ── AX.25 Send I-Frame ──────────────────────────────────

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

pub async fn ax25_send_iframe_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
    text: String,
) -> Result<(), String> {
    check_tab(tab)?;

    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;

    let client_call = c.callsign.clone();
    let client_ssid = c.ssid;

    // A C-tab holds either an outgoing client session or an inbound
    // direct-chat listener session — resolve which one owns this tab.
    let loc = c
        .loc_for_tab(tab)
        .ok_or_else(|| "No session on this tab".to_string())?;

    let (my_call, my_ssid, remote, remote_ssid, digis, ns, nr) = {
        let session = c
            .session_mut(loc)
            .ok_or_else(|| "No session on this tab".to_string())?;
        let (my_call, my_ssid) = session.my_identity(&client_call, client_ssid);
        let (remote, remote_ssid, digis, ns, nr) = session_send_state(session, &app_handle)?;
        (my_call, my_ssid, remote, remote_ssid, digis, ns, nr)
    };

    // Format text: convert \n to \r (linpac convention), ensure trailing \r
    let info_bytes = ax25::normalize_linpac_text(&text);

    // Build and send the I-frame
    let iframe = ax25::build_iframe(
        &remote,
        remote_ssid,
        &my_call,
        my_ssid,
        ns,
        nr,
        &info_bytes,
        &digis,
    );
    kiss::send_kiss(&mut c, &iframe).await?;

    // Emit sent I-frame to Unproto monitor
    emit_sent_frame(
        &app_handle,
        &my_call,
        my_ssid,
        &remote,
        remote_ssid,
        &digis,
        &format!("I N(S)={} N(R)={}", ns, nr),
        "pid=F0(Text)",
        &text,
        "I",
        info_bytes.len(),
        &iframe,
    );

    // Advance N(S) and store pending retry state (oldest frame only)
    let sent_ns = ns;
    if let Some(session) = c.session_mut(loc) {
        store_pending_iframe(session, &text, sent_ns);
    }

    // Read T1/N2 for the retry countdown emit below
    let t1_ms = c.t1_ms;
    let n2_max = c.n2_max;

    // Spawn kernel T1 recovery timer if none is running (single task
    // per session; polls with RR enquiry on the kernel T1 schedule,
    // retransmits only when the peer's reply shows frames still unacked).
    session::ensure_recovery_timer(&mut c, &client_arc, loc, &out_handle(&app_handle));

    // Capture the invisible flag before dropping the lock — the
    // session-sent / session-retry emits below must be suppressed for
    // invisible (server) sessions.
    let invisible = c.session_ref(loc).map(|s| s.invisible).unwrap_or(false);

    // Drop the lock before emitting to prevent deadlock on re-entry
    drop(c);

    // Emit sent event to the frontend
    if !invisible {
        let _ = app_handle.emit(
            "session-sent",
            serde_json::json!({
                "tab": tab,
                "text": text,
            }),
        );
    }

    // Show retry countdown immediately (not after first T1 timeout)
    if !invisible {
        let _ = app_handle.emit(
            "session-retry",
            serde_json::json!({
                "tab": tab,
                "retry": 0,
                "max": n2_max,
                "text": text,
                "t1_ms": t1_ms,
            }),
        );
    }

    return Ok(());
}

// ── AX.25 Disconnect (DISC) ─────────────────────────────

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

pub async fn ax25_disconnect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
) -> Result<(), String> {
    check_tab(tab)?;

    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;

    let client_call = c.callsign.clone();
    let client_ssid = c.ssid;
    let loc = c
        .loc_for_tab(tab)
        .ok_or_else(|| "Not connected or connecting".to_string())?;

    let (my_call, my_ssid, remote, remote_ssid, digis) = {
        let session = c
            .session_mut(loc)
            .ok_or_else(|| "Not connected or connecting".to_string())?;
        // Kernel-faithful gate: DISC is valid from every established
        // state — Connected, TimerRecovery (an RR retry loop MUST be
        // tear-downable), and AwaitingConnect (an in-progress SABM
        // must be aborted on the far end). Only a fully idle session
        // is refused. AwaitingDisconnect is already tearing down —
        // treat as success without re-sending DISC.
        if session.state == session::Ax25ConnState::Disconnected {
            return Err("Not connected or connecting".to_string());
        }
        if session.state == session::Ax25ConnState::AwaitingDisconnect {
            return Ok(());
        }
        let (my_call, my_ssid) = session.my_identity(&client_call, client_ssid);
        (
            my_call,
            my_ssid,
            session.remote.clone(),
            session.remote_ssid,
            session.digis.clone(),
        )
    };

    // Send the first DISC now.
    let disc = ax25::build_disc(&remote, remote_ssid, &my_call, my_ssid, &digis);
    kiss::send_kiss(&mut c, &disc).await?;

    // Emit sent DISC to Unproto.
    emit_sent_frame(
        &app_handle,
        &my_call,
        my_ssid,
        &remote,
        remote_ssid,
        &digis,
        "DISC+",
        "",
        "",
        "DISC+",
        0,
        &disc,
    );

    // Transition to AwaitingDisconnect.
    let session = c
        .session_mut(loc)
        .ok_or_else(|| "Not connected or connecting".to_string())?;
    session.state = session::Ax25ConnState::AwaitingDisconnect;
    session.pending_ns = None;

    // Clear the tab NOW — the frontend blanks on session-disconnected, so
    // the session snaps shut immediately instead of waiting for the UA.
    if !session.invisible {
        let _ = app_handle.emit(
            "session-disconnected",
            serde_json::json!({
                "tab": tab, "reason": "Disconnect requested",
            }),
        );
    }

    // Spawn a single best-effort backup DISC after T1 (total 2). If the
    // first DISC was eaten by noise, this gives the far end one more
    // chance to learn we're down — then we give up locally.
    let disc_handle = spawn_connect_retry(
        RetryTarget::Disc,
        client_arc.clone(),
        loc,
        out_handle(&app_handle),
    );
    session.disc_handle = Some(disc_handle);

    return Ok(());
}

// ── AX.25 Send UI Frame ─────────────────────────────────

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

pub async fn ax25_send_ui_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    dest: String,
    dest_ssid: u8,
    text: String,
    via: String,
) -> Result<(), String> {
    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;

    // Parse digipeater path using shared helper
    let digis: Vec<String> = session::parse_via(&via);

    // Build and send the UI frame
    let ui = ax25::build_ui(
        &dest,
        dest_ssid,
        &c.callsign,
        c.ssid,
        text.as_bytes(),
        &digis,
    );
    kiss::send_kiss(&mut c, &ui).await?;

    // Build radio header and emit to frontend
    let src_label = ax25::fmt_call(&c.callsign, c.ssid);
    let dest_label = ax25::fmt_call(&dest, dest_ssid);
    let via_str = ax25::format_via(&digis);
    let radio_header = format_radio_header(
        &src_label,
        &dest_label,
        &via_str,
        "UI+",
        "pid=F0(Text)",
        text.len(),
    );
    let raw_kiss = ax25::fmt_raw_kiss(&ui);

    let _ = app_handle.emit(
        "ui-sent",
        serde_json::json!({
            "dest": dest,
            "text": text,
            "radio_header": radio_header,
            "raw_kiss": raw_kiss,
        }),
    );

    return Ok(());
}

// ── KISS Disconnect ─────────────────────────────────────

/// Disconnect from the KISS TCP TNC and clean up all resources.
///
/// Aborts the reader task, all keep-alive timers, and the ID beacon.
/// Removes the connection from global AppState.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn kiss_disconnect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
) -> Result<(), String> {
    // The operator asked for the link to go down: the auto-connect supervisor
    // must not put it straight back up.
    state.set_autoconnect_suppressed(true).await;

    // A hardware TNC has no socket to close: it stays in KISS mode after we
    // stop talking, and in KISS it ignores every ASCII command, so the port is
    // dead to any other program (and to the next run of this app if the user
    // turned the setup step off). Leave it as we found it — send the KISS exit
    // sequence so it drops back to command mode.
    let mut closed_endpoint: Option<(String, String, u16)> = None;
    let mut sent_kiss_exit = false;
    {
        let client_arc = find_client(state, &id).await;
        if let Some(arc) = client_arc {
            let mut c = arc.lock().await;
            let serial = matches!(c.protocol, session::Protocol::SERIAL);
            closed_endpoint = Some((
                format!("{:?}", c.protocol),
                c.info.host.clone(),
                c.info.port,
            ));
            // Only a session that put the TNC INTO KISS may take it out again;
            // writing the exit frame into a terminal-mode session just puts
            // junk on the user's screen.
            let entered_kiss = serial
                && kiss_entered()
                    .lock()
                    .map(|mut set| set.remove(&id))
                    .unwrap_or(false);
            if serial && entered_kiss {
                sent_kiss_exit = true;
                if let Some(session::ClientStream::Serial(w)) = c.stream.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    // The padded exit frame leaves KISS; the CR wakes the command
                    // prompt so the next program sees a live `cmd:`, not silence.
                    let mut exit = crate::link::serial::KISS_EXIT.to_vec();
                    exit.push(b'\r');
                    if let Err(e) = w.write_all(&exit).await {
                        log::warn!("serial: could not send KISS exit on disconnect: {e}");
                    }
                    // Give the I/O thread time to actually put the bytes on the
                    // wire before the stream is dropped.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }
    }

    let found = remove_connection_by_id(state, &id).await;
    if !found {
        return Err("Connection not found".to_string());
    }
    // Tell every open viewer the link is down. The operator's click used to be
    // silent: the page flipped its own button and nothing else heard about it,
    // so the monitor showed no "TNC disconnected" line and a second tab kept
    // claiming "Connected". One event, all viewers, and the daily log too.
    let (proto, host, port) = closed_endpoint.unwrap_or_default();
    let endpoint = if port == 0 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let _ = app_handle.emit(
        "tnc-disconnected",
        serde_json::json!({
            "id": id,
            "reason": "operator",
            "protocol": proto,
            "host": host,
            "port": port,
            "kiss_exit": sent_kiss_exit,
        }),
    );
    log_line(&format!(
        "TNC link closed by operator: {} {}",
        proto, endpoint
    ));
    Ok(())
}

// ── Disconnect whatever link is up ───────────────────────
//
// The page is a viewer: it does not own the link. A front-end can therefore
// hold a connection id that the backend has already replaced — the supervisor
// re-dials after a reader failure and stamps a fresh id — and a disconnect
// addressed to that stale id fails with "Connection not found". The page used
// to swallow that error and paint "Disconnected" while the service kept the
// TNC link open, which is worse than useless: it says the opposite of the
// truth.
//
// So an operator's Disconnect does not name an id. It asks the backend to take
// down whatever link is up, which is what the single-link UI means by the word.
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

/// Tear down every live TNC link and report what actually happened.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn disconnect_link(
    state: tauri::State<'_, session::AppState>,
    app_handle: tauri::AppHandle,
) -> Result<DisconnectReport, String> {
    disconnect_link_impl(&state, crate::app::Out::tauri(app_handle)).await
}

pub async fn disconnect_link_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
) -> Result<DisconnectReport, String> {
    // Deliberate teardown: the supervisor must not re-dial five seconds later.
    state.set_autoconnect_suppressed(true).await;

    let ids: Vec<String> = {
        let core = state.core.lock().await;
        core.connections
            .iter()
            .filter_map(|arc| arc.try_lock().ok().map(|c| c.info.id.clone()))
            .collect()
    };

    let mut closed = Vec::new();
    for id in ids {
        // Each protocol's teardown does its own transport cleanup (KISS exit
        // frame for a serial TNC, socket close for TCP); reuse those paths
        // rather than re-implementing the order here.
        let is_agw = connection_is_agw(state, &id).await;
        let res = if is_agw {
            agw_disconnect_server_impl(state, app_handle.clone(), id.clone()).await
        } else {
            kiss_disconnect_impl(state, app_handle.clone(), id.clone()).await
        };
        match res {
            Ok(()) => closed.push(id),
            Err(e) => log::warn!("disconnect_link: {id} not closed: {e}"),
        }
    }

    // Verify here, where the authority lives: a teardown that reported success
    // but left the link up must not be reported as a clean disconnect. The
    // caller gets the honest answer instead of having to ask again.
    let still_up: Vec<String> = {
        let core = state.core.lock().await;
        core.connections
            .iter()
            .filter_map(|arc| match arc.try_lock() {
                Ok(c) if c.info.connected => Some(c.info.id.clone()),
                _ => None,
            })
            .collect()
    };

    Ok(DisconnectReport { closed, still_up })
}

// ── AGW Connect ──────────────────────────────────────────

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

pub async fn agw_connect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
    label: String,
    host: String,
    port: u16,
    callsign: String,
    ssid: u8,
) -> Result<(), String> {
    let addr = format!("{}:{}", host, port);

    // Drop any existing connection to the same host:port first (see
    // remove_connections_to) — prevents duplicate beacon timers when
    // auto-connect fires and the user also clicks Connect manually.
    remove_connections_to(state, &host, port).await;
    state.set_autoconnect_suppressed(false).await;

    let (reader, writer) = crate::app::comm::open_tcp_io(&addr, "AGWPE").await?;
    let my_call = if callsign.is_empty() {
        "N0CALL".to_string()
    } else {
        callsign.clone()
    };

    let client = session::TcpClient::new(
        id.clone(),
        label,
        host,
        port,
        session::Protocol::AGW,
        session::ClientStream::Tcp(writer),
        my_call.clone(),
        ssid,
        &out_handle(&app_handle),
        session::KissTiming::default(),
    );

    let client_arc = Arc::new(Mutex::new(client));

    // Send Register ('X') frame
    {
        let mut c = client_arc.lock().await;
        let register_frame = agw::build_register(&my_call, ssid);
        send_agw_frame(&mut c, &register_frame).await?;
        // Register the message board callsign too, so inbound connects to
        // it are routed to this client (Direwolf dispatches by registered
        // callsign). Read from settings (not the connect-time snapshot) and
        // register even while disabled — the connect gate decides whether
        // to serve or refuse, so enabling the board never requires a
        // desktop reconnect.
        if let crate::bbs_link::BbsGate::Disabled(call, ssid)
        | crate::bbs_link::BbsGate::Enabled(call, ssid) =
            crate::kernel::output::bbs_gate(&app_handle)
        {
            let bbs_register = agw::build_register(&call, ssid);
            let _ = send_agw_frame(&mut c, &bbs_register).await;
        }
    }

    // Enable Monitoring ('m') frame
    {
        let mut c = client_arc.lock().await;
        let mon_frame = agw::build_monitor_toggle();
        send_agw_frame(&mut c, &mon_frame).await?;
    }

    // Start AGW reader task (see spawn_agw_reader)
    let reader_handle = spawn_agw_reader(
        reader,
        client_arc.clone(),
        app_handle.clone(),
        id.clone(),
        my_call.clone(),
    );

    {
        let mut c = client_arc.lock().await;
        c.reader_handle = Some(reader_handle);
        c.info.connected = true;
    }

    // Start beacon timer if enabled in settings
    {
        let beacon_arc = client_arc.clone();
        let beacon_ah = app_handle.clone();
        let handle = spawn_beacon(beacon_arc, beacon_ah, true);
        let mut c = client_arc.lock().await;
        c.beacon_handle = Some(handle);
    }

    {
        let mut core = state.core.lock().await;
        let conns = &mut core.connections;
        conns.push(client_arc);
    }

    let _ = app_handle.emit("tnc-connected", serde_json::json!({ "id": id }));
    Ok(())
}

// ── AGW verbose-monitor parsing helpers ──────────────────
//
// Direwolf's AGWPE monitor echo ("RSP_UNPROTO_MON" etc.) and its own
// transmission echo ("RSP_OWN_TX") carry the same verbose header shape:
//   "1:Fm CALL To DEST Via ... <UI pid=xx Len=xx P=1>...\n<info>"
// Both arms parse the same fields; the two frame-type parsers differ
// deliberately — see below.

// ── AGW frame handlers ───────────────────────────────────

/// RSP_CONNECTED — a connect we initiated succeeded. Route it to the tab
/// that asked (last matching outgoing connect wins) and create the mapping.
async fn on_agw_connected(
    frame: &agw::AgwFrame,
    client: &Arc<Mutex<session::TcpClient>>,
    app_handle: &crate::app::Out,
    my_call: &str,
    tab_map: &mut Vec<agw::TabMapping>,
) {
    let remote = frame.call_from.trim();
    let (remote_call, remote_ssid) = agw::parse_callsign_ssid(remote);
    let my_label = agw::parse_callsign_ssid(my_call).0;
    let remote_label = remote_call.clone();

    // ── Message board: inbound connect to the board callsign ──
    // Direwolf accepted a connection addressed to the board callsign —
    // start a BBS session (no UI tab; engine text flows over AGW data
    // frames). The gate reads settings from DISK so enabling the board
    // mid-session works without a desktop reconnect; a connect to a
    // configured-but-disabled board is refused politely.
    let (ct_base, ct_ssid) = agw::parse_callsign_ssid(frame.call_to.trim());
    let board = crate::kernel::output::bbs_gate(app_handle);
    let is_bbs_connect = match &board {
        crate::bbs_link::BbsGate::Enabled(call, ssid) => ct_base == *call && ct_ssid == *ssid,
        crate::bbs_link::BbsGate::Disabled(call, ssid) if ct_base == *call && ct_ssid == *ssid => {
            let mut c = client.lock().await;
            log_line(&format!(
                "Message board: connect from {} refused (board disabled)",
                remote
            ));
            let d = agw::build_disconnect(0, call, *ssid, &remote_call, remote_ssid);
            let _ = send_agw_frame(&mut c, &d).await;
            return;
        }
        _ => false,
    };
    // ── Direct chat: inbound connect to the operator's own callsign ──
    // Always on (no setting): whoever dials the callsign in the top of
    // Settings gets the next free C-tab. Checked after the board so a
    // board callsign collision resolves in the board's favour.
    //
    // But NOT when one of our own C-tabs dialled this station: Direwolf's
    // connect report names the remote in call_from and US in call_to (both
    // directions), so an outbound connect would otherwise look like an
    // inbound one and be stolen by the listener.
    let outbound_owns = {
        let c = client.lock().await;
        agw_outbound_owns(&c.info.sessions, &remote_call, remote_ssid)
    };
    if !is_bbs_connect && !outbound_owns {
        if let Some(op) = crate::kernel::output::chat_gate(app_handle) {
            if ct_base == op.0 && ct_ssid == op.1 {
                let mut c = client.lock().await;
                let tab = (0..c.info.sessions.len()).find(|t| {
                    c.info.sessions[*t].state == session::Ax25ConnState::Disconnected
                        && !c
                            .server_sessions
                            .iter()
                            .flatten()
                            .any(|s| s.is_chat() && s.tab == *t)
                });
                let free = c.server_sessions.iter().position(|s| s.is_none());
                let (Some(tab), Some(free)) = (tab, free) else {
                    log_line(&format!(
                        "Direct chat: connect from {} refused (all connections busy)",
                        remote
                    ));
                    let d = agw::build_disconnect(0, &op.0, op.1, &remote_call, remote_ssid);
                    let _ = send_agw_frame(&mut c, &d).await;
                    return;
                };
                let mut sess = session::Ax25Session::new(tab);
                sess.role = session::SessionRole::Server;
                sess.kind = session::ServerKind::Chat;
                sess.invisible = false;
                sess.link_external = true;
                sess.local_call = op.0.clone();
                sess.local_ssid = op.1;
                sess.remote = remote_call.clone();
                sess.remote_ssid = remote_ssid;
                sess.state = session::Ax25ConnState::Connected;
                sess.loc = session::SessionLoc::Server(free);
                sess.last_rx_time = Some(std::time::Instant::now());
                c.server_sessions[free] = Some(sess);
                log_line(&format!(
                    "Direct chat: {} connected to {} on C{} (AGWPE)",
                    remote,
                    agw::fmt_display_call(&op.0, op.1),
                    tab + 1
                ));
                drop(c);
                let _ = app_handle.emit(
                    "session-connected",
                    serde_json::json!({
                        "tab": tab,
                        "remote": agw::fmt_display_call(&remote_call, remote_ssid),
                        "incoming": true,
                    }),
                );
                return;
            }
        }
    }

    if is_bbs_connect {
        let mut c = client.lock().await;
        // Refresh the snapshot if settings changed since connect (e.g. the
        // board was enabled mid-session) — cfg/store follow current settings.
        if !c.bbs_enabled {
            log_line(&format!(
                "Message board: listener for {} active (settings picked up mid-session)",
                ct_base
            ));
            c.refresh_bbs_setup(app_handle);
        }
        let busy = c.server_sessions.iter().flatten().count() >= crate::bbs_link::MAX_BBS_SESSIONS;
        if busy {
            // No capacity — tell Direwolf to drop the link
            log_line(&format!(
                "Message board: connect from {} refused ({} users max)",
                remote,
                crate::bbs_link::MAX_BBS_SESSIONS
            ));
            let d =
                agw::build_disconnect(0, &c.bbs_callsign, c.bbs_ssid, &remote_call, remote_ssid);
            let _ = send_agw_frame(&mut c, &d).await;
            return;
        }
        let free = c.server_sessions.iter().position(|s| s.is_none()).unwrap();
        log_line(&format!(
            "Message board: {} connected to board callsign ({} of {} users)",
            remote,
            c.server_sessions.iter().flatten().count() + 1,
            crate::bbs_link::MAX_BBS_SESSIONS
        ));
        // Server-role session in the shared pool. AGW mode: Direwolf owns
        // the link state (link_external=true) — no kernel timers or
        // window-1 queue; replies go out via agw_bbs_send_line.
        let mut sess = session::Ax25Session::new(0);
        sess.role = session::SessionRole::Server;
        sess.invisible = true;
        sess.link_external = true;
        sess.bbs = Some(crate::bbs::BbsSession::new(&remote_call));
        sess.remote = remote_call.clone();
        sess.remote_ssid = remote_ssid;
        sess.max_packet_size = c.max_packet_size;
        sess.state = session::Ax25ConnState::Connected;
        sess.loc = session::SessionLoc::Server(free);
        sess.last_rx_time = Some(std::time::Instant::now());
        c.server_sessions[free] = Some(sess);
        if let Some(store) = c.bbs_store.as_mut() {
            store.record_heard(&remote_call);
        }
        let banner: Vec<String> = {
            let session::TcpClient {
                server_sessions,
                bbs_store,
                bbs_cfg,
                ..
            } = &mut *c;
            // Degrade gracefully instead of panicking if the board store or the
            // fresh server session failed to initialize — never take down the
            // whole reader task over a missing engine.
            let Some(s) = server_sessions[free].as_mut() else {
                return;
            };
            let Some(store) = bbs_store.as_mut() else {
                return;
            };
            let Some(engine) = s.bbs.as_mut() else {
                return;
            };
            let mut lines = engine.connect_output(store, bbs_cfg);
            // Command list line — the kernel server path appends the
            // prompt to the welcome; the AGW path must too, or the
            // connected client never learns the commands.
            lines.push(engine.prompt(bbs_cfg));
            lines
        };
        // Pack the banner to the session's max packet size — one AGW 'D'
        // frame per packed chunk (Direwolf transmits each as one I-frame).
        for packed in session::pack_bbs_lines(&banner, c.max_packet_size) {
            agw_bbs_send_line(&mut c, free, &packed, app_handle).await;
        }
        return;
    }

    // Find the tab that initiated this connection via outgoing_connects.
    // Uses .rfind() (last match) so that if the same callsign was
    // requested from two different tabs, the most recent connect
    // wins — .find() would always return the first (oldest) tab.
    let tab = {
        let c = client.lock().await;
        c.info
            .outgoing_connects
            .iter()
            .rfind(|(remote, _)| remote == &remote_call.to_uppercase())
            .map(|(_, tab)| *tab)
    };
    let tab = match tab {
        Some(t) => t,
        None => return,
    };

    // Clean up the tracked outgoing connect
    {
        let mut c = client.lock().await;
        c.info.outgoing_connects.retain(|(_, t)| *t != tab);
    }

    tab_map.push(agw::TabMapping {
        tab,
        call_from: remote_label.clone(),
        call_to: my_label.clone(),
        remote: remote_call.clone(),
        remote_ssid,
    });

    // Suppress the UI event for invisible (server) sessions.
    let mut invisible = false;
    {
        let mut c = client.lock().await;
        if tab < c.info.sessions.len() {
            let s = &mut c.info.sessions[tab];
            s.state = session::Ax25ConnState::Connected;
            s.remote = remote_call.clone();
            s.remote_ssid = remote_ssid;
            invisible = s.invisible;
        }
    }

    if !invisible {
        let _ = app_handle.emit(
            "session-connected",
            serde_json::json!({
                "tab": tab, "remote": remote_call, "remote_ssid": remote_ssid,
            }),
        );
    }
}

/// RSP_DATA — connected-mode data from Direwolf's AX.25 stack.
async fn on_agw_data(
    frame: &agw::AgwFrame,
    client: &Arc<Mutex<session::TcpClient>>,
    app_handle: &crate::app::Out,
    tab_map: &mut Vec<agw::TabMapping>,
) {
    // ── Message board: feed the engine ──
    // DIRECTIONAL, matching the KISS path (route_bbs_frame gates on
    // dest == board callsign). Only feed frames ADDRESSED TO the board
    // (client→board): a self-connect through a digipeater (e.g. KK6SEN
    // → own KK6SEN-1 via KBANN) loops the board's OWN reply frames back
    // into this app with board as the SOURCE — re-feeding those would
    // inject the banner/prompt text back into the board engine as bogus
    // "input" ("Not a valid command", growing each digipeater cycle).
    // The disconnected handler keeps the bidirectional match (either side
    // may report the drop), but data routing is strictly destination-gated.
    // ── Direct chat: inbound text on the operator-callsign listener ──
    // Directional like the board: only frames ADDRESSED TO the operator
    // callsign are client→us input; our own replies echo back with the
    // operator as the SOURCE and must not be re-rendered as received text.
    if let Some(op) = crate::kernel::output::chat_gate(app_handle) {
        let (ct_base, ct_ssid) = agw::parse_callsign_ssid(frame.call_to.trim());
        let (cf_base, cf_ssid) = agw::parse_callsign_ssid(frame.call_from.trim());
        // Never steal traffic that belongs to one of our own outbound links
        // (peer sits in call_from in both directions, per Direwolf).
        let outbound_owns = {
            let c = client.lock().await;
            agw_outbound_owns(&c.info.sessions, &cf_base, cf_ssid)
        };
        if ct_base == op.0 && ct_ssid == op.1 && !outbound_owns {
            let chat_i = {
                let c = client.lock().await;
                agw_chat_slot(&c, frame.call_from.trim(), frame.call_to.trim(), &op)
            };
            if let Some(i) = chat_i {
                let text = String::from_utf8_lossy(&frame.data)
                    .to_string()
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                let tab = {
                    let c = client.lock().await;
                    c.server_sessions[i].as_ref().map(|s| s.tab)
                };
                if let Some(tab) = tab {
                    let _ = app_handle.emit(
                        "session-iframe",
                        serde_json::json!({ "tab": tab, "text": text, "ns": 0 }),
                    );
                    if session::is_bell_command(&text) {
                        let _ = app_handle.emit("chat-bell", serde_json::json!({ "tab": tab }));
                    }
                }
                return;
            }
        }
    }

    let bbs_i = {
        let c = client.lock().await;
        if !dest_is_board(
            c.bbs_enabled,
            &c.bbs_callsign,
            c.bbs_ssid,
            frame.call_to.trim(),
        ) {
            None
        } else {
            agw_bbs_slot(&c, frame.call_from.trim(), frame.call_to.trim())
        }
    };
    if let Some(i) = bbs_i {
        let text = String::from_utf8_lossy(&frame.data).to_string();
        let (out_lines, hangup) = {
            let mut c = client.lock().await;
            let session::TcpClient {
                server_sessions,
                bbs_store,
                bbs_cfg,
                ..
            } = &mut *c;
            let Some(s) = server_sessions.get_mut(i).and_then(|o| o.as_mut()) else {
                return;
            };
            let Some(store) = bbs_store.as_mut() else {
                return;
            };
            // Shared engine feed (KISS + AGW — ONE implementation).
            session::run_engine_lines(s, store, bbs_cfg, &text)
        };
        if hangup {
            // B(ye) — ask Direwolf to drop the link, then clear the session
            let mut c = client.lock().await;
            let (remote, remote_ssid) = {
                let s = c.server_sessions[i].as_ref().unwrap();
                (s.remote.clone(), s.remote_ssid)
            };
            let d = agw::build_disconnect(0, &c.bbs_callsign, c.bbs_ssid, &remote, remote_ssid);
            let _ = send_agw_frame(&mut c, &d).await;
            c.server_sessions[i] = None;
            return;
        }
        // Pack reply lines to the session's max packet size (KPC-3P style,
        // same as the KISS path — one AGW 'D' frame per packed chunk).
        for packed in {
            let c = client.lock().await;
            let limit = c.server_sessions[i]
                .as_ref()
                .map(|s| s.max_packet_size)
                .unwrap_or(session::BBS_MAX_INFO);
            session::pack_bbs_lines(&out_lines, limit)
        } {
            let mut c = client.lock().await;
            agw_bbs_send_line(&mut c, i, &packed, app_handle).await;
        }
        return;
    }

    let cf = agw::parse_callsign_ssid(frame.call_from.trim()).0;
    let ct = agw::parse_callsign_ssid(frame.call_to.trim()).0;
    let tab = tab_map
        .iter()
        .find(|m| (m.call_from == cf || m.call_from == ct) && (m.call_to == cf || m.call_to == ct))
        .map(|m| m.tab);

    if let Some(tab) = tab {
        let text = String::from_utf8_lossy(&frame.data)
            .to_string()
            .replace("\r\n", "\n")
            .replace('\r', "\n");

        // Emit immediately — the frontend debounces rapid I-frame
        // bursts with a 200ms coalescing timer, so we don't need
        // backend-side buffering for AGW. This keeps the connected
        // tab in sync with the unproto monitor.
        let invisible = {
            let c = client.lock().await;
            tab < c.info.sessions.len() && c.info.sessions[tab].invisible
        };
        if !invisible {
            let _ = app_handle.emit(
                "session-iframe",
                serde_json::json!({
                    "tab": tab, "text": text, "ns": 0,
                }),
            );
        }
    }
}

/// RSP_DISCONNECTED — Direwolf reports the link dropped (or a connect
/// attempt failed). Reset the mapped session, or the awaiting-connect
/// session Direwolf never confirmed.
async fn on_agw_disconnected(
    frame: &agw::AgwFrame,
    client: &Arc<Mutex<session::TcpClient>>,
    app_handle: &crate::app::Out,
    tab_map: &mut Vec<agw::TabMapping>,
) {
    let cf = agw::parse_callsign_ssid(frame.call_from.trim()).0;
    let ct = agw::parse_callsign_ssid(frame.call_to.trim()).0;

    // ── Message board: Direwolf dropped a BBS link ──
    let bbs_i = {
        let c = client.lock().await;
        agw_bbs_slot(&c, frame.call_from.trim(), frame.call_to.trim())
    };
    if let Some(i) = bbs_i {
        let mut c = client.lock().await;
        c.server_sessions[i] = None;
        return;
    }

    // ── Direct chat: Direwolf dropped a chat link ──
    if let Some(op) = crate::kernel::output::chat_gate(app_handle) {
        let chat_i = {
            let c = client.lock().await;
            agw_chat_slot(&c, frame.call_from.trim(), frame.call_to.trim(), &op)
        };
        if let Some(i) = chat_i {
            let mut c = client.lock().await;
            let tab = c.server_sessions[i].as_ref().map(|s| s.tab);
            c.server_sessions[i] = None;
            drop(c);
            if let Some(tab) = tab {
                let _ = app_handle.emit(
                    "session-disconnected",
                    serde_json::json!({ "tab": tab, "reason": "Disconnected" }),
                );
            }
            return;
        }
    }

    if let Some(pos) = tab_map.iter().position(|m| {
        (m.call_from == cf || m.call_from == ct) && (m.call_to == cf || m.call_to == ct)
    }) {
        let mapping = tab_map.remove(pos);
        let tab = mapping.tab;

        // Suppress the UI event for invisible (server) sessions.
        let mut invisible = false;
        {
            let mut c = client.lock().await;
            if tab < c.info.sessions.len() {
                let s = &mut c.info.sessions[tab];
                s.state = session::Ax25ConnState::Disconnected;
                s.remote.clear();
                s.remote_ssid = 0;
                s.reset();
                invisible = s.invisible;
            }
        }
        if !invisible {
            let _ = app_handle.emit(
                "session-disconnected",
                serde_json::json!({
                    "tab": tab, "reason": "Remote disconnected",
                }),
            );
        }
    }
    // No tab mapping — check if this is a failed connect attempt
    // (session was in AwaitingConnect but Direwolf never got a UA)
    else {
        let mut c = client.lock().await;
        for (tab, s) in c.info.sessions.iter_mut().enumerate() {
            if s.state == session::Ax25ConnState::AwaitingConnect
                && (s.remote == cf || s.remote == ct)
            {
                s.state = session::Ax25ConnState::Disconnected;
                s.remote.clear();
                s.remote_ssid = 0;
                s.reset();
                if !s.invisible {
                    let _ = app_handle.emit(
                        "session-disconnected",
                        serde_json::json!({
                            "tab": tab, "reason": "Failed to connect",
                        }),
                    );
                }
                break;
            }
        }
    }
}

/// RSP_REGISTER_RESULT — callsign registration with the AGWPE engine.
fn on_agw_register_result(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    let success = frame.data.first().copied().unwrap_or(0) == 1;
    if success {
        let _ = app_handle.emit(
            "system-message",
            serde_json::json!({
                "text": format!("AGW registered: {}", frame.call_from.trim()),
            }),
        );
    }
}

/// RSP_UNPROTO_MON / RSP_INFO_MON / RSP_SUPER_MON — frames heard on
/// channel. Parsed from the AGWPE verbose-monitor header.
async fn on_agw_monitor(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    // ── Always try to strip AGWPE verbose-monitor header ──
    // The verbose format looks like:
    //   "1:Fm CALL To DEST Via ... <UI pid=xx Len=xx>...\n<info>"
    // or sometimes "...[timestamp]<info>" without newline.
    // Parse what we can from the first line, and always try to split
    // the raw info field from any header prefix.
    let data_str_lossy = String::from_utf8_lossy(&frame.data);
    let first_line = data_str_lossy.lines().next().unwrap_or("");

    let clean_first = strip_agw_line_prefix(first_line);
    let is_verbose = clean_first.starts_with("Fm ");

    // ── Extract verbose-line metadata (via, pid, frame type) ──
    let (verbose_via, verbose_pid_str, verbose_frame_type) = if is_verbose {
        let via = parse_verbose_via(clean_first);
        let pid_str = parse_verbose_pid(clean_first);
        // Full parser folds the P/F token (and I-frame N(S)/N(R)) into the
        // label — "UI+" / "I00+" — matching the KISS path and OWN_TX
        // (v0.9.3 +/- parity). The fallback below stays bare because the
        // non-verbose path has no P-bit information to append.
        let vft = parse_verbose_frame_type(clean_first);
        (via, pid_str, vft)
    } else {
        (String::new(), String::new(), String::new())
    };

    // ── Extract raw info field (strip verbose header if present) ──
    let payload_bytes: Vec<u8> =
        split_after_verbose_header(&frame.data).unwrap_or_else(|| frame.data.clone());

    // ── Callsigns from AGW frame header ──
    let cf = frame.call_from.trim();
    let ct = frame.call_to.trim();
    let (src_call, src_ssid) = agw::parse_callsign_ssid(cf);
    let (dst_call, dst_ssid) = agw::parse_callsign_ssid(ct);
    let src_label = agw::fmt_display_call(&src_call, src_ssid);
    let dst_label = agw::fmt_display_call(&dst_call, dst_ssid);

    // ── Frame type (UI / I / RR / SABM etc) ──
    let ft = if !verbose_frame_type.is_empty() {
        verbose_frame_type
    } else {
        match frame.kind {
            agw::RSP_UNPROTO_MON => "UI".to_string(),
            agw::RSP_INFO_MON => "I".to_string(),
            _ => fallback_frame_type(frame),
        }
    };

    // ── PID label ──
    // Use verbose PID if available (more accurate than AGW header PID)
    let actual_pid_byte = actual_pid(&verbose_pid_str, frame.pid);

    // Strip AGWPE line-number prefixes from the payload
    let payload_prefix_stripped = strip_agw_line_prefixes(&payload_bytes);

    // ── NET/ROM detection and display ──
    let (display_text, pid_label, frame_type) = format_monitor_payload(
        &payload_bytes,
        &payload_prefix_stripped,
        actual_pid_byte,
        &ft,
    );

    // ── Radio header with via path ──
    let radio_header = agw_radio_header(
        &src_label,
        &dst_label,
        &verbose_via,
        &frame_type,
        &pid_label,
        payload_prefix_stripped.len(),
    );

    // ── Emit unproto frame ──
    // RSP_UNPROTO_MON shows frames heard on channel — including digipeater
    // repeats of our own frames (different via paths with asterisks).
    // No dedup here — each frame has potentially different via path info
    // that the user wants to see (which digipeaters repeated).
    let formatted = format!("{}>{}: {}", src_label, dst_label, display_text);
    crate::session::emit_unproto_frame(
        app_handle,
        &src_label,
        &dst_label,
        &display_text,
        &formatted,
        &frame_type,
        &[],
        &radio_header,
        "",
        false,
    );

    // NOTE: The frontend handles I-frame burst coalescing (200ms debounce),
    // so no backend-side flush-on-supervisory is needed for AGW. The old
    // rx_buffers code was never populated and has been removed. Cleanup.
}

/// RSP_OWN_TX — Direwolf echoes our own transmission. Same verbose parsing
/// as monitored frames, but with the full frame-type label (P/F-folded) and
/// sent=true so the frontend styles it as an outgoing packet.
async fn on_agw_own_tx(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    let cf = frame.call_from.trim();
    let ct = frame.call_to.trim();
    let (src_call, src_ssid) = agw::parse_callsign_ssid(cf);
    let (dst_call, dst_ssid) = agw::parse_callsign_ssid(ct);
    let src_label = agw::fmt_display_call(&src_call, src_ssid);
    let dst_label = agw::fmt_display_call(&dst_call, dst_ssid);

    // Parse the verbose AGWPE echo to extract via path, PID, frame type
    let data_str = String::from_utf8_lossy(&frame.data);
    let first_line = data_str.lines().next().unwrap_or("");

    let clean_first = strip_agw_line_prefix(first_line);

    // Extract via path from verbose line
    let via = if clean_first.starts_with("Fm ") {
        parse_verbose_via(clean_first)
    } else {
        String::new()
    };

    // Parse verbose PID: "pid=xx"
    let verbose_pid = parse_verbose_pid(clean_first);

    // Parse verbose frame type with P/F folding (see verbose_ft_full)
    let verbose_ft = parse_verbose_frame_type(clean_first);

    // Determine actual PID byte
    let actual_pid_byte = actual_pid(&verbose_pid, frame.pid);

    // Extract payload bytes (after verbose header)
    let payload_bytes: Vec<u8> = split_after_verbose_header(&frame.data).unwrap_or_else(|| {
        // Fallback: use raw data minus the verbose header via bracket
        let data_s = String::from_utf8_lossy(&frame.data);
        if let Some(bracket) = data_s.rfind(']') {
            let raw_start = bracket + 1;
            if raw_start < frame.data.len() {
                frame.data[raw_start..]
                    .iter()
                    .take_while(|&&b| b != 0)
                    .copied()
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            frame
                .data
                .iter()
                .take_while(|&&b| b != 0)
                .copied()
                .collect()
        }
    });

    // ── NET/ROM detection ──
    let (display_text, pid_label, frame_type) =
        format_monitor_payload(&payload_bytes, &payload_bytes, actual_pid_byte, &verbose_ft);

    let radio_header = agw_radio_header(
        &src_label,
        &dst_label,
        &via,
        &frame_type,
        &pid_label,
        payload_bytes.len(),
    );

    // ── Register sent frame (frontend dedup toggle handles display dedup) ──
    let formatted = format!("{}>{}: {}", src_label, dst_label, display_text);
    crate::session::emit_unproto_frame(
        app_handle,
        &src_label,
        &dst_label,
        &display_text,
        &formatted,
        &frame_type,
        &[],
        &radio_header,
        "",
        true,
    );
}

/// RSP_ERROR — AGWPE engine reported an error.
fn on_agw_error(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    let err = String::from_utf8_lossy(&frame.data).to_string();
    let _ = app_handle.emit(
        "system-message",
        serde_json::json!({ "text": format!("AGW: {}", err) }),
    );
}

/// Route an incoming AGWPE frame to the handler for its kind.
async fn route_agw_frame(
    frame: &agw::AgwFrame,
    client: &Arc<Mutex<session::TcpClient>>,
    app_handle: &crate::app::Out,
    my_call: &str,
    tab_map: &mut Vec<agw::TabMapping>,
) {
    match frame.kind {
        agw::RSP_CONNECTED => on_agw_connected(frame, client, app_handle, my_call, tab_map).await,
        agw::RSP_DATA => on_agw_data(frame, client, app_handle, tab_map).await,
        agw::RSP_DISCONNECTED => on_agw_disconnected(frame, client, app_handle, tab_map).await,
        agw::RSP_REGISTER_RESULT => on_agw_register_result(frame, app_handle),
        agw::RSP_UNPROTO_MON | agw::RSP_INFO_MON | agw::RSP_SUPER_MON => {
            on_agw_monitor(frame, app_handle).await
        }
        agw::RSP_OWN_TX => on_agw_own_tx(frame, app_handle).await,
        agw::RSP_ERROR => on_agw_error(frame, app_handle),
        // A kind this build doesn't handle (new AGWPE response, version
        // mismatch) — log it so missing frames are diagnosable instead
        // of silently vanishing.
        _ => log::warn!("AGW: unhandled frame kind {:?}", frame.kind),
    }
}

// ── AGW Send Frame ─────────────────────────────────────
async fn send_agw_frame(client: &mut session::TcpClient, data: &[u8]) -> Result<(), String> {
    let w = client.writer()?;
    w.write_all(data)
        .await
        .map_err(|e| format!("Send failed: {}", e))
}

// ── AGW Message Board helpers ──────────────────────────

/// Find the BBS session whose call pair matches an AGW frame's
/// call_from/call_to (one side is the board callsign, the other the
/// session's remote). Compares base callsign + SSID.
fn agw_bbs_slot(c: &session::TcpClient, call_from: &str, call_to: &str) -> Option<usize> {
    if !c.bbs_enabled {
        return None;
    }
    let (cf, cfs) = agw::parse_callsign_ssid(call_from.trim());
    let (ct, cts) = agw::parse_callsign_ssid(call_to.trim());
    c.server_sessions.iter().position(|s| {
        s.as_ref().is_some_and(|x| {
            let bbs_matches = |base: &str, ss: u8| base == c.bbs_callsign && ss == c.bbs_ssid;
            let remote_matches = |base: &str, ss: u8| base == x.remote && ss == x.remote_ssid;
            (bbs_matches(&cf, cfs) && remote_matches(&ct, cts))
                || (bbs_matches(&ct, cts) && remote_matches(&cf, cfs))
        })
    })
}

/// A C-tab already dialled this peer, so an AGW "connect complete" naming it is
/// the answer to OUR SABM — not an inbound call to the operator callsign.
///
/// Direwolf reports a completed connect with the remote as `call_from` and us as
/// `call_to` in both directions, so `call_to == operator callsign` is true for
/// outgoing links too. Without this guard the chat listener claims every
/// outbound connect, allocates a listener tab, and the dialling tab never leaves
/// AwaitingConnect (Direwolf says connected, we say "Not connected to any
/// station"). Same class of bug as `client_session_owns` on the KISS path.
fn agw_outbound_owns(sessions: &[session::Ax25Session], base: &str, ssid: u8) -> bool {
    sessions.iter().any(|s| {
        s.state != session::Ax25ConnState::Disconnected && s.remote == base && s.remote_ssid == ssid
    })
}

/// Server-pool slot for a direct-chat link: the pair (remote, operator
/// callsign) in either direction. Only chat sessions match — board sessions
/// are found by `agw_bbs_slot`.
fn agw_chat_slot(
    c: &session::TcpClient,
    call_from: &str,
    call_to: &str,
    op: &(String, u8),
) -> Option<usize> {
    let (cf, cfs) = agw::parse_callsign_ssid(call_from.trim());
    let (ct, cts) = agw::parse_callsign_ssid(call_to.trim());
    c.server_sessions.iter().position(|s| {
        s.as_ref().is_some_and(|x| {
            if !x.is_chat() {
                return false;
            }
            let op_matches = |base: &str, ss: u8| base == op.0 && ss == op.1;
            let remote_matches = |base: &str, ss: u8| base == x.remote && ss == x.remote_ssid;
            (op_matches(&cf, cfs) && remote_matches(&ct, cts))
                || (op_matches(&ct, cts) && remote_matches(&cf, cfs))
        })
    })
}

/// True when a frame's DESTINATION (call_to) is the board callsign. Used to
/// gate the board-data feed: only frames addressed TO the board are treated
/// as client→board input. Mirrors the KISS board gate (dest == board), so a
/// self-connect echo (board as the frame SOURCE) is never re-fed as input.
fn dest_is_board(bbs_enabled: bool, bbs_call: &str, bbs_ssid: u8, call_to: &str) -> bool {
    if !bbs_enabled {
        return false;
    }
    let (ct, cts) = agw::parse_callsign_ssid(call_to.trim());
    ct == bbs_call && cts == bbs_ssid
}

#[cfg(test)]
mod agw_bbs_direction_tests {
    use super::*;

    /// dest_is_board must distinguish the frame DIRECTION: only frames whose
    /// destination (call_to) is the board are client→board input. The board's
    /// own reply frames looped back through a digipeater have the board as the
    /// SOURCE (call_to = client), so they must NOT be considered board input.
    #[test]
    fn dest_is_board_requires_destination_is_board() {
        // Client → board: dest is the board, so it's real board input.
        assert!(dest_is_board(true, "KK6SEN", 1, "KK6SEN-1"));
        assert!(dest_is_board(true, "KK6SEN", 1, "KK6SEN-1 "));
        // Board → client (self-connect echo through digi): dest is the client,
        // so it must NOT be fed to the board engine as input.
        assert!(!dest_is_board(true, "KK6SEN", 1, "KK6SEN"));
        // Board disabled → nothing is board input.
        assert!(!dest_is_board(false, "KK6SEN", 1, "KK6SEN-1"));
    }
}

/// Send one BBS output line as an AGW data frame from the board callsign,
/// with an unproto-monitor echo (AGW mode has no KISS TX echo).
async fn agw_bbs_send_line(
    c: &mut session::TcpClient,
    i: usize,
    line: &str,
    app_handle: &crate::app::Out,
) {
    let Some(s) = c.server_sessions.get(i).and_then(|o| o.as_ref()) else {
        return;
    };
    let (remote, remote_ssid) = (s.remote.clone(), s.remote_ssid);
    let mut text = line.to_string();
    text.push_str("\r\n");
    let frame = agw::build_data(
        0,
        &c.bbs_callsign,
        c.bbs_ssid,
        &remote,
        remote_ssid,
        text.as_bytes(),
    );
    if send_agw_frame(c, &frame).await.is_err() {
        return;
    }
    let src_label = agw::fmt_display_call(&c.bbs_callsign, c.bbs_ssid);
    let dst_label = agw::fmt_display_call(&remote, remote_ssid);
    let radio_header = agw_radio_header(&src_label, &dst_label, "", "I", "F0(Text)", text.len());
    crate::session::emit_unproto_frame(
        app_handle,
        &src_label,
        &dst_label,
        &text,
        &format!("{}>{}: {}", src_label, dst_label, text.trim_end()),
        "I",
        &[],
        &radio_header,
        "",
        true,
    );
}

// ── AGW AX.25 Connect (Send 'C' frame) ──────────────────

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

pub async fn agw_ax25_connect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
    remote: String,
    remote_ssid: u8,
    via: String,
) -> Result<(), String> {
    check_tab(tab)?;
    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;
    let my_call = c.callsign.clone();
    let my_ssid = c.ssid;

    {
        let s = &mut c.info.sessions[tab];
        s.state = session::Ax25ConnState::AwaitingConnect;
        s.remote = remote.to_uppercase();
        s.remote_ssid = remote_ssid;
        // NOTE: s.digis is intentionally NOT set here — AGWPE/Direwolf
        // handles digipeater routing internally. The via string is parsed
        // below and used only to build the AGW connect-via frame.
        s.reset();
    }

    // Track this outgoing connect so RSP_CONNECTED routes to the right tab
    c.info.outgoing_connects.retain(|(_, t)| *t != tab);
    c.info.outgoing_connects.push((remote.to_uppercase(), tab));

    // Parse digipeater path using shared helper
    let digis: Vec<String> = session::parse_via(&via);

    let agw_frame = if digis.is_empty() {
        agw::build_connect(0, &my_call, my_ssid, &remote, remote_ssid)
    } else {
        agw::build_connect_via(0, &my_call, my_ssid, &remote, remote_ssid, &digis)
    };
    send_agw_frame(&mut c, &agw_frame).await?;

    // App-side echo: Direwolf's RSP_OWN_TX gate only echoes UI frames
    // (server.c `datakind != 'U'` → break) — the SABM we asked Direwolf
    // to transmit is never echoed back to us. Emit it ourselves so the
    // connect attempt shows in the unproto panel (KISS-mode parity).
    // Label is SABM+ (P=1 connect request); Direwolf may actually send
    // SABME first if its config uses v2.2 for this station.
    {
        let (my_base, my_s) = agw::parse_callsign_ssid(&my_call);
        let src_label = agw::fmt_display_call(&my_base, if my_s != 0 { my_s } else { my_ssid });
        let (r_base, r_s) = agw::parse_callsign_ssid(&remote);
        let dst_label = agw::fmt_display_call(&r_base, if r_s != 0 { r_s } else { remote_ssid });
        let via_disp = digis.join(",");
        let radio_header = agw_radio_header(&src_label, &dst_label, &via_disp, "SABM+", "00", 0);
        crate::session::emit_unproto_frame(
            &app_handle,
            &src_label,
            &dst_label,
            "",
            &format!("{}>{}: [SABM+]", src_label, dst_label),
            "SABM+",
            &digis,
            &radio_header,
            "",
            true,
        );
    }

    if !c.info.sessions[tab].invisible {
        let _ = app_handle.emit(
            "session-connecting",
            serde_json::json!({ "tab": tab, "remote": remote, "remote_ssid": remote_ssid }),
        );
    }

    return Ok(());
}

// ── AGW Send Connected Data ──────────────────────────────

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

pub async fn agw_send_data_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
    text: String,
) -> Result<(), String> {
    check_tab(tab)?;
    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;
    let client_call = c.callsign.clone();
    let client_ssid = c.ssid;
    // Resolve which session owns the tab (outgoing client or inbound chat).
    let loc = c
        .loc_for_tab(tab)
        .ok_or_else(|| "Not connected".to_string())?;
    let (my_call, my_ssid, remote, remote_ssid) = {
        let s = c
            .session_mut(loc)
            .ok_or_else(|| "Not connected".to_string())?;
        if s.state != session::Ax25ConnState::Connected {
            return Err("Not connected".to_string());
        }
        let (my_call, my_ssid) = s.my_identity(&client_call, client_ssid);
        (my_call, my_ssid, s.remote.clone(), s.remote_ssid)
    };

    let info_bytes = ax25::normalize_linpac_text(&text);

    let agw_frame = agw::build_data(0, &my_call, my_ssid, &remote, remote_ssid, &info_bytes);
    send_agw_frame(&mut c, &agw_frame).await?;

    // App-side echo: Direwolf never echoes I-frames back ('T' gate is
    // UI-only), so emit our own transmission here with sent=true so it
    // shows in the unproto panel in red, alongside the remote's replies.
    // Label is bare "I" — N(S)/N(R) belong to Direwolf's stack in AGWPE
    // mode, so the app can't show sequence digits like received frames do.
    {
        let display_text = text.replace("\r\n", "\n").replace('\r', "\n");
        let (my_base, my_s) = agw::parse_callsign_ssid(&my_call);
        let src_label = agw::fmt_display_call(&my_base, if my_s != 0 { my_s } else { my_ssid });
        let (r_base, r_s) = agw::parse_callsign_ssid(&remote);
        let dst_label = agw::fmt_display_call(&r_base, if r_s != 0 { r_s } else { remote_ssid });
        let radio_header = agw_radio_header(
            &src_label,
            &dst_label,
            "",
            "I",
            "F0(Text)",
            info_bytes.len(),
        );
        crate::session::emit_unproto_frame(
            &app_handle,
            &src_label,
            &dst_label,
            &display_text,
            &format!("{}>{}: {}", src_label, dst_label, display_text),
            "I",
            &[],
            &radio_header,
            "",
            true,
        );
    }

    // The session-sent event below still drives the connected-mode message window.
    if !c.info.sessions[tab].invisible {
        let _ = app_handle.emit(
            "session-sent",
            serde_json::json!({ "tab": tab, "text": text }),
        );
    }
    return Ok(());
}

// ── AGW Disconnect Session ──────────────────────────────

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

pub async fn agw_disconnect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
) -> Result<(), String> {
    check_tab(tab)?;
    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;
    let client_call = c.callsign.clone();
    let client_ssid = c.ssid;
    let loc = c
        .loc_for_tab(tab)
        .ok_or_else(|| "Not connected".to_string())?;
    let (my_call, my_ssid, remote, remote_ssid, connected) = {
        // Kernel-faithful gate: allow disconnect from every established
        // state, including TimerRecovery (an RR retry loop MUST be
        // tear-downable). Only a fully idle session is refused.
        let s = c
            .session_mut(loc)
            .ok_or_else(|| "Not connected".to_string())?;
        let connected = s.state != session::Ax25ConnState::Disconnected;
        let (my_call, my_ssid) = s.my_identity(&client_call, client_ssid);
        (my_call, my_ssid, s.remote.clone(), s.remote_ssid, connected)
    };
    if !connected {
        return Err("Not connected".to_string());
    }

    let agw_frame = agw::build_disconnect(0, &my_call, my_ssid, &remote, remote_ssid);
    send_agw_frame(&mut c, &agw_frame).await?;

    // App-side echo: same rationale as the connect echo — Direwolf's
    // RSP_OWN_TX is UI-only, so our DISC never comes back. Emit it
    // ourselves so the disconnect attempt is visible in the panel.
    {
        let (my_base, my_s) = agw::parse_callsign_ssid(&my_call);
        let src_label = agw::fmt_display_call(&my_base, if my_s != 0 { my_s } else { my_ssid });
        let (r_base, r_s) = agw::parse_callsign_ssid(&remote);
        let dst_label = agw::fmt_display_call(&r_base, if r_s != 0 { r_s } else { remote_ssid });
        let radio_header = agw_radio_header(&src_label, &dst_label, "", "DISC+", "00", 0);
        crate::session::emit_unproto_frame(
            &app_handle,
            &src_label,
            &dst_label,
            "",
            &format!("{}>{}: [DISC+]", src_label, dst_label),
            "DISC+",
            &[],
            &radio_header,
            "",
            true,
        );
    }

    // A direct-chat listener session lives in the server pool — drop it there
    // (and clear its C-tab). Direwolf's RSP_DISCONNECTED arrives later and
    // finds no slot, which is harmless.
    if let session::SessionLoc::Server(i) = loc {
        let tab_no = c
            .server_sessions
            .get(i)
            .and_then(|o| o.as_ref())
            .map(|s| s.tab);
        c.server_sessions[i] = None;
        drop(c);
        if let Some(t) = tab_no {
            let _ = app_handle.emit(
                "session-disconnected",
                serde_json::json!({ "tab": t, "reason": "Disconnect requested" }),
            );
        }
        return Ok(());
    }

    c.info.sessions[tab].state = session::Ax25ConnState::Disconnected;
    c.info.sessions[tab].remote.clear();
    c.info.sessions[tab].pending_ns = None;

    return Ok(());
}

// ── AGW Send UI Frame ───────────────────────────────────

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

pub async fn agw_send_ui_impl(
    state: &session::AppState,
    _app_handle: crate::app::Out,
    conn_id: String,
    dest: String,
    dest_ssid: u8,
    text: String,
    via: String,
) -> Result<(), String> {
    let client_arc = find_client(state, &conn_id)
        .await
        .ok_or_else(|| "Connection not found".to_string())?;
    let mut c = client_arc.lock().await;
    let my_call = c.callsign.clone();
    let my_ssid = c.ssid;

    let digis: Vec<String> = session::parse_via(&via);

    let agw_frame = if digis.is_empty() {
        agw::build_unproto(0, &my_call, my_ssid, &dest, dest_ssid, text.as_bytes())
    } else {
        agw::build_unproto_via(
            0,
            &my_call,
            my_ssid,
            &dest,
            dest_ssid,
            &digis,
            text.as_bytes(),
        )
    };
    send_agw_frame(&mut c, &agw_frame).await?;

    // NOTE: no app-side sent echo here — AGWPE mode relies on the TNC's
    // RSP_OWN_TX echo so each transmission appears exactly once in the panel.

    return Ok(());
}

// ── AGW Disconnect from Server ──────────────────────────

/// Disconnect from the AGWPE server.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn agw_disconnect_server_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
) -> Result<(), String> {
    // Explicit teardown: keep the auto-connect supervisor hands-off.
    state.set_autoconnect_suppressed(true).await;
    let found = remove_connection_by_id(state, &id).await;
    if !found {
        return Err("Connection not found".to_string());
    }
    let _ = app_handle.emit(
        "tnc-disconnected",
        serde_json::json!({ "id": id, "reason": "operator" }),
    );
    log_line(&format!("AGWPE link closed by operator: {id}"));
    Ok(())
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

pub async fn connection_snapshot_impl(
    state: &session::AppState,
) -> Result<serde_json::Value, String> {
    Ok(crate::app::comm::connections_json(state).await)
}

// ── Daily Log Files ─────────────────────────────────────────
//
// The app writes one log file per day per kind into the app data dir
// (where settings.json lives): YYMMDD_raw.log, YYMMDD_unproto.log,
// YYMMDD_connected.log, YYMMDD_admin.log, YYMMDD_settings.log. All of
// them are written by the backend (the kernel's events are tapped in
// `app::daily_log`); `append_log` stays exposed only for page-level
// diagnostics such as JS errors.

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

/// One admin-console exchange: reply lines + whether the session hung up
/// (B(ye) — the frontend closes the overlay).
#[derive(serde::Serialize)]
pub struct PbbsAdminView {
    pub lines: Vec<String>,
    pub hangup: bool,
}

/// Load a board config fresh from current settings, and ensure the shared
/// admin-console session (`AppCore::admin_bbs`) AND its board store
/// (`AppCore::admin_bbs_store`) are ready. This is the LOCAL, no-RF admin
/// console — it does NOT require a connected TNC; the board data lives on
/// disk, so an enabled board in Settings is enough.
///
/// The store is refreshed from disk ONLY when the console is idle (at the
/// command menu) or has none yet. A message being composed (Subject/Body
/// mode) MUST keep the same in-memory store: the kernel advances `next_id`
/// when the SUBJECT line is entered and only persists it when `/EX` saves —
/// reloading mid-compose discards that increment, so every message reuses
/// id 1 and `next_id` never moves on disk.
///
/// Returns `(admin session ref, admin store ref, cfg, operator callsign)`.
async fn ensure_admin_console<'a>(
    core: &'a mut crate::app::state::AppCore,
    app_handle: &crate::app::Out,
) -> Result<
    (
        &'a mut Option<crate::bbs::BbsSession>,
        &'a mut Option<crate::bbs::BbsStore>,
        crate::bbs::BbsConfig,
        String,
    ),
    String,
> {
    let s = crate::settings::load_settings_or_default();
    let setup = crate::bbs_link::BbsSetup::from_settings(&s, &out_handle(app_handle).data_dir());
    if !setup.enabled {
        return Err("Message board is not enabled — enable it in Settings first".to_string());
    }
    let idle = core.admin_bbs.as_ref().is_none_or(|sess| sess.at_command());
    if idle || core.admin_bbs_store.is_none() {
        core.admin_bbs_store = setup.store;
    }
    let operator = if s.callsign.trim().is_empty() {
        "N0CALL".to_string()
    } else {
        s.callsign.trim().to_uppercase()
    };
    Ok((
        &mut core.admin_bbs,
        &mut core.admin_bbs_store,
        setup.cfg,
        operator,
    ))
}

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

pub async fn pbbs_admin_open_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
) -> Result<PbbsAdminView, String> {
    pbbs_admin_reset_impl(state, app_handle).await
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

pub async fn pbbs_admin_reset_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
) -> Result<PbbsAdminView, String> {
    let mut core = state.core.lock().await;
    // Clear = reload the board from disk: drop the held store so
    // ensure_admin_console loads a fresh snapshot for the new session.
    // (A stale held store would show an outdated banner/message list.)
    core.admin_bbs_store = None;
    let (admin_bbs, store, cfg, operator) = ensure_admin_console(&mut core, &app_handle).await?;
    *admin_bbs = Some(crate::bbs::BbsSession::new(&operator));
    let sess = admin_bbs.as_ref().unwrap();
    let mut lines = Vec::new();
    // The store may be None only transiently (disabled board returns Err
    // above); treat it as an empty board rather than panicking.
    if let Some(store) = store.as_ref() {
        lines.extend(sess.connect_output(store, &cfg));
    }
    lines.push(sess.prompt(&cfg));
    Ok(PbbsAdminView {
        lines,
        hangup: false,
    })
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

pub async fn pbbs_admin_send_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    line: String,
) -> Result<PbbsAdminView, String> {
    let mut core = state.core.lock().await;
    let (admin_bbs, store, cfg, operator) = ensure_admin_console(&mut core, &app_handle).await?;
    if admin_bbs.is_none() {
        *admin_bbs = Some(crate::bbs::BbsSession::new(&operator));
    }
    let reply = {
        let sess = admin_bbs.as_mut().unwrap();
        // The store is held across calls (see ensure_admin_console), so a
        // message compose — SUBJECT line increments next_id, /EX saves —
        // happens against ONE store instance. Without it every message
        // reused id 1 (the all-messages-#1 bug).
        let Some(store) = store.as_mut() else {
            return Err("Message board store not loaded".to_string());
        };
        sess.handle_line(&line, store, &cfg)
    };
    let mut lines = reply.lines;
    if reply.hangup {
        // B(ye) — reset the local session so the console starts fresh next open.
        *admin_bbs = Some(crate::bbs::BbsSession::new(&operator));
        return Ok(PbbsAdminView {
            lines,
            hangup: true,
        });
    }
    if admin_bbs.as_ref().unwrap().at_command() {
        lines.push(admin_bbs.as_ref().unwrap().prompt(&cfg));
    }
    Ok(PbbsAdminView {
        lines,
        hangup: false,
    })
}

/// Live count of connected message-board users, for the PBBS badge.
/// Sums occupied slots in the shared board `server_sessions` pool across the
/// active connection(s) — 0..=MAX_BBS_SESSIONS. Read-only: does not touch the
/// kernel, so it reflects the same slots the keepalive/recovery timers free.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn pbbs_users(state: tauri::State<'_, session::AppState>) -> Result<PbbsUsers, String> {
    pbbs_users_impl(&state).await
}

pub async fn pbbs_users_impl(state: &session::AppState) -> Result<PbbsUsers, String> {
    let core = state.core.lock().await;
    let mut users = 0usize;
    for client in &core.connections {
        if let Ok(c) = client.try_lock() {
            // Only live *board* sessions are users. The pool also holds
            // direct-chat sessions (an inbound call to the operator's own
            // callsign) and slots left in Disconnected while a teardown
            // completes — neither is a board user, and counting them made the
            // badge read "PBBS 1/4" with nobody on the board.
            users += c
                .server_sessions
                .iter()
                .flatten()
                .filter(|s| {
                    s.bbs.is_some()
                        && s.state != crate::kernel::session::Ax25ConnState::Disconnected
                })
                .count();
        }
    }
    Ok(PbbsUsers {
        users,
        max: crate::bbs_link::MAX_BBS_SESSIONS,
    })
}

/// Live board-user count result.
#[derive(serde::Serialize)]
pub struct PbbsUsers {
    pub users: usize,
    pub max: usize,
}

// ── Connect/Disconnect Retry Timer ────────────────────────
//
// If no UA/DM is received within T1, resend the SABM (or DISC) up to N2_MAX
// times with linear backoff. On exhaustion, force the session to Disconnected.

/// Which connect-mode control frame the retry loop resends on T1 expiry.
#[derive(Clone, Copy)]
pub(crate) enum RetryTarget {
    Sabm,
    Disc,
}

impl RetryTarget {
    /// The state the session must be in for this retry to be valid.
    fn expected_state(&self) -> session::Ax25ConnState {
        match self {
            RetryTarget::Sabm => session::Ax25ConnState::AwaitingConnect,
            RetryTarget::Disc => session::Ax25ConnState::AwaitingDisconnect,
        }
    }

    fn build_frame(
        &self,
        dest: &str,
        dest_ssid: u8,
        src: &str,
        src_ssid: u8,
        digis: &[String],
    ) -> Vec<u8> {
        match self {
            RetryTarget::Sabm => ax25::build_sabm(dest, dest_ssid, src, src_ssid, digis),
            RetryTarget::Disc => ax25::build_disc(dest, dest_ssid, src, src_ssid, digis),
        }
    }

    fn timeout_reason(&self) -> &'static str {
        match self {
            RetryTarget::Sabm => "Connect timeout (no UA response)",
            RetryTarget::Disc => "Disconnect timeout (no UA response)",
        }
    }

    /// Clear this target's retry-task handle on the session (task is done).
    fn clear_handle(&self, session: &mut session::Ax25Session) {
        match self {
            RetryTarget::Sabm => session.sabm_handle = None,
            RetryTarget::Disc => session.disc_handle = None,
        }
    }
}

pub(crate) fn spawn_connect_retry(
    target: RetryTarget,
    client_arc: std::sync::Arc<tokio::sync::Mutex<session::TcpClient>>,
    loc: session::SessionLoc,
    app_handle: std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Read T1 and N2 from the client's configured values
        let (t1_ms, n2_max) = {
            let c = client_arc.lock().await;
            (c.t1_ms, c.n2_max)
        };
        // DISC option C: fire exactly ONE best-effort backup (2 total), then
        // give up locally right after. SABM keeps the full N2 cycle.
        let force_after_send = matches!(target, RetryTarget::Disc);
        let ceiling = if force_after_send { 1 } else { n2_max };
        for retry_num in 1..=ceiling {
            let delay_ms = if retry_num == 1 {
                t1_ms
            } else {
                session::kernel_t1_ms(t1_ms, (retry_num - 1) as u8)
            };
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            let mut c = client_arc.lock().await;
            {
                let Some(s) = c.session_ref(loc) else {
                    break;
                };
                if s.state != target.expected_state() {
                    break;
                }
            }
            // Clone before mutable borrow to satisfy borrow checker
            let my_call = c.callsign.clone();
            let my_ssid = c.ssid;
            let frame = {
                let Some(s) = c.session_mut(loc) else {
                    break;
                };
                let remote = s.remote.clone();
                let remote_ssid = s.remote_ssid;
                let digis = s.digis.clone();
                let frame = target.build_frame(&remote, remote_ssid, &my_call, my_ssid, &digis);
                s.last_send_time = Some(std::time::Instant::now());
                frame
            };
            let _ = kiss::send_kiss(&mut c, &frame).await;
            crate::session::emit_tx_frame(app_handle.as_ref(), &frame);
            if force_after_send {
                // Give up locally right after the single backup DISC.
                let Some(s) = c.session_mut(loc) else {
                    break;
                };
                s.state = session::Ax25ConnState::Disconnected;
                s.pending_ns = None;
                if !s.invisible {
                    let _ = app_handle.emit(
                        "session-disconnected",
                        serde_json::json!(
                        {"tab": loc.index(), "reason": target.timeout_reason()}),
                    );
                }
                break;
            }
            if retry_num >= n2_max {
                // Kernel: n2count == N2 → disconnect ETIMEDOUT, no further retries
                let Some(s) = c.session_mut(loc) else {
                    break;
                };
                s.state = session::Ax25ConnState::Disconnected;
                s.pending_ns = None;
                if !s.invisible {
                    let _ = app_handle.emit(
                        "session-disconnected",
                        serde_json::json!(
                        {"tab": loc.index(), "reason": target.timeout_reason()}),
                    );
                }
                break;
            }
        }
        let mut c = client_arc.lock().await;
        if let Some(s) = c.session_mut(loc) {
            target.clear_handle(s);
        }
    })
}

// ── Unified Protocol Commands ──────────────────────────────
//
// These unified commands dispatch to KISS or AGW implementations
// based on the protocol stored in TcpClient. New frontend code
// can call these instead of the protocol-specific variants.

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

pub async fn connect_to_server_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
    label: String,
    host: String,
    port: u16,
    callsign: String,
    ssid: u8,
    protocol: session::Protocol,
) -> Result<(), String> {
    match protocol {
        session::Protocol::KISS => {
            kiss_connect_impl(state, app_handle, id, label, host, port, callsign, ssid).await
        }
        session::Protocol::AGW => {
            agw_connect_impl(state, app_handle, id, label, host, port, callsign, ssid).await
        }
        // Serial TNCs carry a device path where TCP carries a host, and the
        // baud rate where TCP carries a port. The dedicated `connect_serial`
        // command is the normal path (it takes a u32 baud); this arm keeps the
        // generic entry point working for API callers and auto-connect.
        session::Protocol::SERIAL => {
            let out = out_handle(&app_handle);
            let init_kiss = out
                .load_settings()
                .ok()
                .flatten()
                .map(|s| s.tnc_init_kiss)
                .unwrap_or(true);
            serial_connect_impl(
                state,
                app_handle,
                id,
                label,
                host,
                port as u32,
                callsign,
                ssid,
                init_kiss,
            )
            .await
        }
    }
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

pub async fn connect_session_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
    remote: String,
    remote_ssid: u8,
    via: String,
) -> Result<(), String> {
    // Check protocol from the stored connection
    let is_agw = connection_is_agw(state, &conn_id).await;
    if is_agw {
        agw_ax25_connect_impl(state, app_handle, conn_id, tab, remote, remote_ssid, via).await
    } else {
        ax25_connect_impl(state, app_handle, conn_id, tab, remote, remote_ssid, via).await
    }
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

pub async fn send_connected_data_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    tab: usize,
    text: String,
) -> Result<(), String> {
    let is_agw = connection_is_agw(state, &conn_id).await;
    if is_agw {
        agw_send_data_impl(state, app_handle, conn_id, tab, text).await
    } else {
        ax25_send_iframe_impl(state, app_handle, conn_id, tab, text).await
    }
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

pub async fn send_ui_frame_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    conn_id: String,
    dest: String,
    dest_ssid: u8,
    text: String,
    via: String,
) -> Result<(), String> {
    let is_agw = connection_is_agw(state, &conn_id).await;
    if is_agw {
        agw_send_ui_impl(state, app_handle, conn_id, dest, dest_ssid, text, via).await
    } else {
        ax25_send_ui_impl(state, app_handle, conn_id, dest, dest_ssid, text, via).await
    }
}

// ── Tests: beacon scheduler ──────────────────────────────

#[cfg(test)]
mod beacon_tests {
    use super::*;

    fn cfg(t: &str, d: &str, v: &str) -> (String, String, String) {
        (t.to_string(), d.to_string(), v.to_string())
    }

    fn sched(next: Option<u64>, c: Option<(String, String, String)>, iv: u64) -> BeaconSched {
        BeaconSched {
            next_send_at_ms: next,
            last_cfg: c,
            last_interval_secs: iv,
        }
    }

    #[test]
    fn disabled_is_never_scheduled() {
        let st = sched(Some(1_000_000), Some(cfg("hi", "BEACON", "")), 900);
        let (s, send) = beacon_tick(2_000_000, false, "hi", "BEACON", "", 900, &st);
        assert!(!send);
        assert_eq!(s, BeaconSched::default());
    }

    #[test]
    fn fresh_enable_schedules_verification_beacon_soon() {
        let st = BeaconSched::default();
        let (s, send) = beacon_tick(100_000, true, "hi", "BEACON", "", 900, &st);
        assert!(!send);
        assert_eq!(s.next_send_at_ms, Some(105_000));
        assert_eq!(s.last_cfg, Some(cfg("hi", "BEACON", "")));
        assert_eq!(s.last_interval_secs, 900);
    }

    #[test]
    fn unrelated_save_never_touches_schedule() {
        let st = sched(Some(500_000), Some(cfg("hi", "BEACON", "KBANN")), 900);
        let (s, send) = beacon_tick(400_000, true, "hi", "BEACON", "KBANN", 900, &st);
        assert!(!send);
        assert_eq!(
            s.next_send_at_ms,
            Some(500_000),
            "schedule must survive unrelated saves"
        );
    }

    #[test]
    fn text_change_triggers_single_verification() {
        let st = sched(Some(500_000), Some(cfg("old", "BEACON", "")), 900);
        let (s, send) = beacon_tick(400_000, true, "new", "BEACON", "", 900, &st);
        assert!(!send);
        assert_eq!(s.next_send_at_ms, Some(405_000));
        assert_eq!(s.last_cfg, Some(cfg("new", "BEACON", "")));
    }

    #[test]
    fn digi_string_change_triggers_verification_not_spam() {
        // One change → one verification. A second identical save does nothing.
        let st = sched(Some(500_000), Some(cfg("hi", "BEACON", "DIGI1")), 900);
        let (s1, _) = beacon_tick(400_000, true, "hi", "BEACON", "DIGI1 DIGI2", 900, &st);
        assert_eq!(s1.next_send_at_ms, Some(405_000));
        // Same fields again (e.g. a repeat auto-save): schedule untouched.
        let (s2, send2) = beacon_tick(401_000, true, "hi", "BEACON", "DIGI1 DIGI2", 900, &s1);
        assert!(!send2);
        assert_eq!(s2.next_send_at_ms, Some(405_000));
    }

    #[test]
    fn interval_change_resets_countdown_no_early_beacon() {
        let st = sched(Some(500_000), Some(cfg("hi", "BEACON", "")), 900);
        let (s, send) = beacon_tick(400_000, true, "hi", "BEACON", "", 300, &st);
        assert!(!send);
        assert_eq!(
            s.next_send_at_ms,
            Some(700_000),
            "countdown resets to new interval"
        );
        assert_eq!(s.last_interval_secs, 300);
    }

    #[test]
    fn interval_change_is_not_sent_even_if_old_schedule_was_due() {
        let st = sched(Some(390_000), Some(cfg("hi", "BEACON", "")), 900);
        let (s, send) = beacon_tick(405_000, true, "hi", "BEACON", "", 300, &st);
        assert!(!send);
        assert_eq!(s.next_send_at_ms, Some(705_000));
    }

    #[test]
    fn due_beacon_sends_and_reschedules_at_interval() {
        let st = sched(Some(400_000), Some(cfg("hi", "BEACON", "")), 900);
        let (s, send) = beacon_tick(405_000, true, "hi", "BEACON", "", 900, &st);
        assert!(send);
        assert_eq!(s.next_send_at_ms, Some(1_305_000));
    }

    #[test]
    fn text_and_interval_changed_together_verify_text_then_new_cadence() {
        let st = sched(Some(500_000), Some(cfg("old", "BEACON", "")), 900);
        let (s, send) = beacon_tick(400_000, true, "new", "BEACON", "", 300, &st);
        assert!(!send);
        assert_eq!(
            s.next_send_at_ms,
            Some(405_000),
            "text change wins for verification"
        );
        assert_eq!(
            s.last_interval_secs, 300,
            "cadence updates for after the verification"
        );
    }
}

#[cfg(test)]
mod agw_outbound_ownership_tests {
    use super::*;

    /// REGRESSION (v0.11.28/29, AGWPE only): Direwolf reports a completed
    /// connect with the REMOTE in call_from and US in call_to — in both
    /// directions. So an outbound link's completion looks exactly like an
    /// inbound call to the operator callsign, and the chat listener claimed it:
    /// a listener tab lit up, the dialling tab stayed in AwaitingConnect, and
    /// typing produced "Not connected to any station" while Direwolf logged
    /// "Stream N: Connected".
    #[test]
    fn outbound_connect_owns_its_peer_in_agw() {
        let mut dialling = session::Ax25Session::new(0);
        dialling.remote = "KJOHN".to_string();
        dialling.remote_ssid = 0;
        dialling.state = session::Ax25ConnState::AwaitingConnect;

        let sessions = vec![dialling, session::Ax25Session::new(1)];
        assert!(
            agw_outbound_owns(&sessions, "KJOHN", 0),
            "AwaitingConnect owns the peer — the completion is ours"
        );
        assert!(
            !agw_outbound_owns(&sessions, "KK6SEN", 8),
            "the operator's own callsign is never a dialled peer"
        );
        assert!(
            !agw_outbound_owns(&sessions, "KJOHN", 7),
            "a different SSID is a different station"
        );

        let mut torn_down = sessions.clone();
        torn_down[0].state = session::Ax25ConnState::Disconnected;
        assert!(
            !agw_outbound_owns(&torn_down, "KJOHN", 0),
            "a torn-down tab no longer owns the peer, so the listener may answer"
        );
    }
}
