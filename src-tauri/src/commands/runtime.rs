// ── Command layer: TNC readers and the beacon ──────────────
//
// The long-running tasks the command layer spawns: the KISS and AGW reader
// loops and the beacon ticker. Split out so the dispatch surface stays small.

use super::*;

/// Common handling for a read failure: count strikes, and after 3
/// consecutive failures mark the connection dead, notify the frontend,
/// and return true so the reader loop can exit. Otherwise sleep briefly
/// to ride through network blips (WiFi re-association, router reboot).
pub(crate) async fn handle_read_failure(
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
pub(crate) fn spawn_kiss_reader(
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
pub(crate) fn spawn_agw_reader(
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
