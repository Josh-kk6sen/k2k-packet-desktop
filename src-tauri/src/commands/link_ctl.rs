// ── Command layer: TNC link control ────────────────────────
//
// Opening and closing the link: KISS over TCP, KISS over serial, the id-less
// teardown the Disconnect button uses, and the supervisor handshake.

use super::*;

#[allow(clippy::too_many_arguments)]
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
pub(crate) async fn finish_connect(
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
    app_handle.emit("tnc-connected", serde_json::json!({ "id": id }));

    Ok(())
}

// ── Serial KISS (local hardware TNC) ─────────────────────

#[allow(clippy::too_many_arguments)]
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
        crate::link::serial::enter_kiss(
            &mut writer,
            &mut reader,
            crate::link::serial::TncDialect::Kantronics,
        )
        .await?;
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

// ── OpenTNC (AE6EO firmware / NA6D hardware) over serial ──
//
// A single protocol entry whose transport mode (AGWPE or KISS) is chosen under
// it. Unlike the Kantronics serial path, the app runs the TNC setup itself on
// connect — there is no "enter … on connect" control to tick — and reverts the
// TNC to its command mode on disconnect.

#[allow(clippy::too_many_arguments)]
/// Connect to an OpenTNC over its USB-C serial port in AGWPE or KISS mode.
///
/// `mode` is the settings `openTncMode` value (`"AGWPE"` or `"KISS"`, anything
/// else treated as KISS). On connect the app sends the matching setup command
/// (`AGWPE NOW` / `KISS NOW`) and records that it entered the mode, so Disconnect
/// can send the matching revert (AGWPE `Q` frame / KISS `C0 FF C0`).
pub async fn opentnc_connect_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
    label: String,
    device: String,
    baud: u32,
    callsign: String,
    ssid: u8,
    mode: String,
) -> Result<(), String> {
    use crate::link::serial::{self, SerialConfig, TncDialect};

    // One reader per tty: refuse if the console holds it.
    if let Some(open_on) = crate::link::console::status().await {
        if open_on == device {
            return Err(format!(
                "The TNC console is open on {device} — close it before connecting"
            ));
        }
    }
    remove_connections_to(state, &device, 0).await;
    state.set_autoconnect_suppressed(false).await;

    let (mut writer, mut reader) = serial::open(&SerialConfig {
        path: device.clone(),
        baud,
    })?;

    let out = out_handle(&app_handle);
    let timing = session::KissTiming::from_settings_or_default(out.as_ref());
    let agwpe = mode.eq_ignore_ascii_case("AGWPE");
    let my_call = if callsign.is_empty() {
        "N0CALL".to_string()
    } else {
        callsign
    };

    if agwpe {
        serial::enter_agwpe(&mut writer, &mut reader).await?;
        if let Ok(mut set) = agw_entered().lock() {
            set.insert(id.clone());
        }
    } else {
        serial::enter_kiss(&mut writer, &mut reader, TncDialect::OpenTnc).await?;
        if let Ok(mut set) = kiss_entered().lock() {
            set.insert(id.clone());
        }
    }

    let client = session::TcpClient::new(
        id.clone(),
        label,
        device,
        0,
        session::Protocol::OPEN_TNC,
        session::ClientStream::Serial(writer),
        my_call.clone(),
        ssid,
        &out,
        timing,
    );
    let client_arc = Arc::new(Mutex::new(client));

    // The reader task is transport-agnostic: KISS frames or AGWPE frames.
    let reader_handle = if agwpe {
        spawn_agw_reader(
            reader,
            client_arc.clone(),
            app_handle.clone(),
            id.clone(),
            my_call.clone(),
        )
    } else {
        spawn_kiss_reader(reader, client_arc.clone(), app_handle.clone(), id.clone())
    };

    {
        let mut c = client_arc.lock().await;
        if agwpe {
            // Register our callsign (and the message-board callsign) with the
            // TNC's AGWPE server, then enable monitoring.
            let register_frame = agw::build_register(&my_call, ssid);
            let _ = send_agw_frame(&mut c, &register_frame).await;
            if let crate::bbs_link::BbsGate::Disabled(call, s)
            | crate::bbs_link::BbsGate::Enabled(call, s) =
                crate::kernel::output::bbs_gate(&app_handle)
            {
                let bbs_register = agw::build_register(&call, s);
                let _ = send_agw_frame(&mut c, &bbs_register).await;
            }
            let mon_frame = agw::build_monitor_toggle();
            let _ = send_agw_frame(&mut c, &mon_frame).await;
        } else {
            // Attach the live KISS TX adapter and apply the saved TNC parameters.
            let mut link = crate::link::kiss::KissLink::new();
            let _ = crate::link::Link::connect(&mut link, &c.info.host, c.info.port);
            c.link = Some(Box::new(link));
            let _ = kiss::send_kiss_command(&mut c, kiss::CMD_TXDELAY, timing.txdelay).await;
            let _ = kiss::send_kiss_command(&mut c, kiss::CMD_P, timing.p).await;
            let _ = kiss::send_kiss_command(&mut c, kiss::CMD_SLOT_TIME, timing.slot_time).await;
        }
        c.reader_handle = Some(reader_handle);
        c.info.connected = true;
    }

    finish_connect(state, &app_handle, id, client_arc).await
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
pub(crate) async fn serial_device_in_use(state: &session::AppState, device: &str) -> bool {
    let clients = {
        let core = state.core.lock().await;
        core.connections.clone()
    };
    for arc in clients {
        let c = arc.lock().await;
        if matches!(
            c.protocol,
            session::Protocol::SERIAL | session::Protocol::OPEN_TNC
        ) && c.info.host == device
        {
            return true;
        }
    }
    false
}

/// Disconnect from the KISS TCP TNC and clean up all resources.
///
/// Aborts the reader task, all keep-alive timers, and the ID beacon.
/// Removes the connection from global AppState.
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
            let open_tnc = matches!(c.protocol, session::Protocol::OPEN_TNC);
            let serial = matches!(
                c.protocol,
                session::Protocol::SERIAL | session::Protocol::OPEN_TNC
            );
            closed_endpoint = Some((
                format!("{:?}", c.protocol),
                c.info.host.clone(),
                c.info.port,
            ));
            // Only a session that put the TNC INTO a mode may take it out again;
            // writing exit bytes into a terminal-mode session just puts junk on
            // the user's screen. KISS (Kantronics serial + OpenTNC KISS) reverts
            // with `C0 FF C0`; AGWPE-over-serial reverts with an AGWPE `Q` frame.
            let entered_kiss = serial
                && kiss_entered()
                    .lock()
                    .map(|mut set| set.remove(&id))
                    .unwrap_or(false);
            let entered_agw = agw_entered()
                .lock()
                .map(|mut set| set.remove(&id))
                .unwrap_or(false);
            if serial && entered_kiss {
                sent_kiss_exit = true;
                if let Some(session::ClientStream::Serial(w)) = c.stream.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    // Leave KISS with the dialect's own exit (OpenTNC documents
                    // the bare `C0 FF C0`; a Kantronics re-syncs on the padded
                    // form). The trailing CR wakes the command prompt so the next
                    // program sees a live `cmd:`, not silence.
                    let dialect = if open_tnc {
                        crate::link::serial::TncDialect::OpenTnc
                    } else {
                        crate::link::serial::TncDialect::Kantronics
                    };
                    let mut exit = crate::link::serial::kiss_exit(dialect).to_vec();
                    exit.push(b'\r');
                    if let Err(e) = w.write_all(&exit).await {
                        log::warn!("serial: could not send KISS exit on disconnect: {e}");
                    }
                    // Give the I/O thread time to actually put the bytes on the
                    // wire before the stream is dropped.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            } else if entered_agw {
                if let Some(session::ClientStream::Serial(w)) = c.stream.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    // A well-formed AGWPE 'Q' frame returns the TNC to its
                    // command console (firmware Q_handler), then we drop the port.
                    let exit = crate::agw::build_exit();
                    if let Err(e) = w.write_all(&exit).await {
                        log::warn!("serial: could not send AGWPE exit on disconnect: {e}");
                    }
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
    app_handle.emit(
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
