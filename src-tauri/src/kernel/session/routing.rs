// ── Inbound frame routing ─────────────────────────────────────────────
//
// Part of the `kernel::session` module (split for readability). Re-exported
// by the module root, so `crate::session::X` resolves exactly as before.

use super::*;

// ── Utility Helpers ──────────────────────────────────────

/// Parse a via/digipeater string into a Vec of uppercase callsigns.
/// Accepts space, comma, or whitespace as delimiters.
/// Empty strings are filtered out.
pub fn parse_via(via: &str) -> Vec<String> {
    if via.is_empty() {
        vec![]
    } else {
        via.split(|c: char| c == ',' || c.is_whitespace())
            .map(|s| s.to_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

// ── Incoming Frame Processing ────────────────────────────
//
// This is the heart of the state machine. Called by the KISS reader task
// whenever a complete AX.25 frame arrives. It:
//   1. Parses the AX.25 frame
//   2. Classifies the frame type (I, S, U, UI, NET/ROM)
//   3. Emits to the Unproto monitor panel
//   4. Runs the connected-mode state machine for each session
//   5. Handles deferred operations (keep-alive spawns, RR responses, UA)

/// Process a single incoming AX.25 frame from a KISS connection.
///
/// `payload` = full AX.25 bytes after the KISS command byte has been stripped
/// (addresses + control + PID + info).
pub async fn process_incoming_frame(
    payload: &[u8],
    client_arc: &Arc<Mutex<TcpClient>>,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) {
    let raw_kiss_hex = ax25::fmt_raw_kiss(payload);

    // Step 1: Parse the AX.25 frame
    // If it doesn't parse as AX.25, show it as raw hex on the monitor
    if let Some(f) = ax25::parse_ax25_frame(payload) {
        // Step 2: Classify the frame type
        let frame_type = ax25::classify_frame_type(f.control);

        // Step 3: Build display labels
        let src_label = ax25::fmt_call(&f.src, f.src_ssid);
        let dest_label = ax25::fmt_call(&f.dest, f.dest_ssid);

        // Step 4: Detect NET/ROM frames. NET/ROM's AX.25 layer-3 PID is 0xCF
        // and only 0xCF — 0x01 is the "layer 3 implemented" PID bit pattern,
        // not a NET/ROM frame, and labelling it NET/ROM hid the real PID.
        let is_netrom = f.pid == 0xCF;

        if is_netrom {
            emit_netrom_frame(
                app_handle,
                &src_label,
                &dest_label,
                &f.digis,
                &f.info,
                f.pid,
                &raw_kiss_hex,
            )
            .await;
        } else {
            // Step 5: Handle connected-mode AX.25 frames
            handle_ax25_frame(
                app_handle,
                client_arc,
                &f.dest,
                f.dest_ssid,
                &f.src,
                f.src_ssid,
                &f.digis,
                f.control,
                f.pid,
                &f.info,
                &src_label,
                &dest_label,
                &frame_type,
                &raw_kiss_hex,
                f.src_c_bit,
            )
            .await;
        }
    } else {
        // Can't parse as AX.25 — show as raw hex fallback
        let hex = ax25::fmt_raw_kiss(payload);
        let formatted = format!("[RAW] {}", hex);
        emit_unproto_frame(
            app_handle.as_ref(),
            "?",
            "?",
            &hex,
            &formatted,
            "RAW",
            &[],
            "",
            &raw_kiss_hex,
            false,
        );
    }
}

/// Emit a raw AX.25 frame that was only *seen on the monitor*.
///
/// This is the OpenTNC AGWPE `'K'` (raw monitor) path. It parses and renders
/// exactly like the KISS path, but deliberately does **not** run the
/// connected-mode state machine: the AGWPE stack already delivers any frame
/// addressed to us through its own `RSP_DATA`/`RSP_CONNECTED` responses, so
/// routing the monitor copy too would process the same frame twice.
pub fn process_monitored_frame(
    payload: &[u8],
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) {
    let raw_kiss_hex = ax25::fmt_raw_kiss(payload);

    match ax25::parse_ax25_frame(payload) {
        Some(f) => {
            let frame_type = ax25::classify_frame_type(f.control);
            let src_label = ax25::fmt_call(&f.src, f.src_ssid);
            let dest_label = ax25::fmt_call(&f.dest, f.dest_ssid);
            let digi_labels: Vec<String> = ax25::fmt_digi_labels(&f.digis);
            let radio_header = ax25::build_radio_header(
                &src_label,
                &dest_label,
                &f.digis,
                &frame_type,
                f.control,
                f.pid,
                f.info.len(),
            );
            let info_text = ax25::info_to_string(&f.info);
            let is_data_frame = frame_type.starts_with("UI")
                || (frame_type.starts_with('I') && !frame_type.starts_with("ID"));
            let formatted = if is_data_frame && !info_text.is_empty() {
                format!("{}>{}: {}", src_label, dest_label, info_text)
            } else {
                format!("{}>{}: [{}]", src_label, dest_label, frame_type)
            };
            let display_info = if is_data_frame {
                info_text
            } else {
                String::new()
            };

            emit_unproto_frame(
                app_handle.as_ref(),
                &src_label,
                &dest_label,
                &display_info,
                &formatted,
                &frame_type,
                &digi_labels,
                &radio_header,
                &raw_kiss_hex,
                false,
            );
        }
        None => {
            // Can't parse as AX.25 — show it as raw hex, same as the KISS path.
            let formatted = format!("[RAW] {}", raw_kiss_hex);
            emit_unproto_frame(
                app_handle.as_ref(),
                "?",
                "?",
                &raw_kiss_hex,
                &formatted,
                "RAW",
                &[],
                "",
                &raw_kiss_hex,
                false,
            );
        }
    }
}

/// Emit a NET/ROM frame to the unproto monitor panel.
async fn emit_netrom_frame(
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    src_label: &str,
    dest_label: &str,
    digis: &[(String, u8, bool)],
    info: &[u8],
    pid: u8,
    raw_kiss_hex: &str,
) {
    // Callers only reach here for PID 0xCF; print the PID from the frame.
    let pid_str = format!("{:02X}", pid);
    let via_str = ax25::fmt_via(digis);

    if let Some((netrom_display, _header_suffix)) = crate::netrom::parse_netrom_frame(info) {
        // Successfully parsed NET/ROM content
        let radio_header = if via_str.is_empty() {
            format!(
                "radio: fm {} to {} ctl NET/ROM pid={}(NET/ROM) len {}",
                src_label,
                dest_label,
                pid_str,
                info.len()
            )
        } else {
            format!(
                "radio: fm {} to {} {} ctl NET/ROM pid={}(NET/ROM) len {}",
                src_label,
                dest_label,
                via_str,
                pid_str,
                info.len()
            )
        };
        let digi_labels: Vec<String> = ax25::fmt_digi_labels(digis);
        emit_unproto_frame(
            app_handle.as_ref(),
            src_label,
            dest_label,
            &netrom_display,
            &netrom_display,
            "NET/ROM",
            &digi_labels,
            &radio_header,
            raw_kiss_hex,
            false,
        );
    } else {
        // NET/ROM parse failed — show raw hex
        let hex = ax25::fmt_raw_kiss(info);
        let radio_header = if via_str.is_empty() {
            format!(
                "radio: fm {} to {} ctl NET/ROM pid={}(NET/ROM) len {}",
                src_label,
                dest_label,
                pid_str,
                info.len()
            )
        } else {
            format!(
                "radio: fm {} to {} {} ctl NET/ROM pid={}(NET/ROM) len {}",
                src_label,
                dest_label,
                via_str,
                pid_str,
                info.len()
            )
        };
        let netrom_display = format!("[NET/ROM] {}", hex);
        let digi_labels: Vec<String> = ax25::fmt_digi_labels(digis);
        emit_unproto_frame(
            app_handle.as_ref(),
            src_label,
            dest_label,
            &netrom_display,
            &netrom_display,
            "NET/ROM",
            &digi_labels,
            &radio_header,
            raw_kiss_hex,
            false,
        );
    }
}

#[allow(clippy::too_many_arguments)]
/// Handle a regular AX.25 frame (not NET/ROM) — emit to monitor + run state machine.
/// Build a linpac-style radio header line like:
async fn handle_ax25_frame(
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    client_arc: &Arc<Mutex<TcpClient>>,
    dest: &str,
    dest_ssid: u8,
    src: &str,
    src_ssid: u8,
    digis: &[(String, u8, bool)],
    control: u8,
    pid: u8,
    info: &[u8],
    src_label: &str,
    dest_label: &str,
    frame_type: &str,
    raw_kiss_hex: &str,
    src_c_bit: bool,
) {
    // Decode info field as text for display
    let info_text = ax25::info_to_string(info);
    let info_text_clone = info_text.clone();

    // For I-frames, show N(S)/N(R) in the display
    // classify_frame_type returns "I00-", "I11^", etc.
    let type_info = if frame_type.starts_with('I') && !frame_type.starts_with("ID") {
        let ns = (control >> 1) & 0x07;
        let nr = (control >> 5) & 0x07;
        if info_text_clone.is_empty() {
            format!("[I N(S)={} N(R)={}]", ns, nr)
        } else {
            info_text_clone
        }
    } else if frame_type.starts_with("UI") {
        info_text_clone
    } else {
        String::new()
    };

    // Build linpac-style radio header
    let radio_header = ax25::build_radio_header(
        src_label,
        dest_label,
        digis,
        frame_type,
        control,
        pid,
        info.len(),
    );

    // Build formatted display text
    // I-frame types are "I00-", "I11+", etc.; UI frames are "UI-" or "UI+"
    let is_data_frame = frame_type.starts_with("UI")
        || (frame_type.starts_with('I') && !frame_type.starts_with("ID"));
    let formatted = if is_data_frame {
        if frame_type.starts_with('I') && type_info.is_empty() {
            format!("{}>{}: [{}]", src_label, dest_label, frame_type)
        } else {
            format!("{}>{}: {}", src_label, dest_label, type_info)
        }
    } else {
        format!("{}>{}: [{}]", src_label, dest_label, frame_type)
    };

    // Decode the display info for the unproto entry
    let display_info = if is_data_frame {
        info_text.clone()
    } else if type_info.is_empty() {
        String::new()
    } else {
        type_info.clone()
    };

    let digi_labels: Vec<String> = ax25::fmt_digi_labels(digis);
    emit_unproto_frame(
        app_handle.as_ref(),
        src_label,
        dest_label,
        &display_info,
        &formatted,
        frame_type,
        &digi_labels,
        &radio_header,
        raw_kiss_hex,
        false,
    );

    // ── Inbound listener routing (dest-keyed) ──
    // A LIVE client session owns frames from its remote. An outbound connect's
    // UA / RR / I-frames are addressed to our own callsign, so without this
    // gate the chat listener swallows them and the C-tab never leaves
    // AwaitingConnect (remote shows connected, we never do). Checked first,
    // before any gate can claim the frame.
    let client_owns_src = {
        let c = client_arc.lock().await;
        client_session_owns(&c.info.sessions, src, src_ssid)
    };

    // Two listeners answer inbound connects: the message board (its own
    // callsign) and direct chat (the operator's callsign from the top of
    // Settings). Routing by DEST is what keeps a station connected to both a
    // C-tab and a listener from being double-processed — tabs match by src.
    //
    // The gates read settings from DISK on every frame (cached 1s), so
    // enabling or changing a listener mid-session takes effect without a
    // reconnect. The board wins when both listeners are configured to the
    // same callsign+SSID.
    let route: Option<ServerKind> = {
        let gate = crate::kernel::output::bbs_gate(app_handle.as_ref());
        let board_hit = matches!(
            &gate,
            crate::bbs_link::BbsGate::Enabled(call, ssid) if dest == call && dest_ssid == *ssid
        );
        if board_hit {
            let mut c = client_arc.lock().await;
            if let crate::bbs_link::BbsGate::Enabled(call, ssid) = &gate {
                if !c.bbs.enabled || &c.bbs.callsign != call || c.bbs.ssid != *ssid {
                    app_handle.log_line(&format!(
                        "Message board: listener for {} active (settings picked up mid-session)",
                        call
                    ));
                    c.refresh_bbs_setup(app_handle.as_ref());
                }
            }
            Some(ServerKind::Board)
        } else if let crate::bbs_link::BbsGate::Disabled(call, ssid) = &gate {
            if dest == call && dest_ssid == *ssid && crate::ax25::is_sabm_ctl(control) {
                app_handle.log_line(&format!(
                    "Message board: ignoring SABM from {}-{} to {} (board disabled)",
                    src, src_ssid, call
                ));
                None
            } else {
                chat_target(app_handle, dest, dest_ssid, client_owns_src)
            }
        } else {
            chat_target(app_handle, dest, dest_ssid, client_owns_src)
        }
    };
    if let Some(kind) = route {
        route_server_frame(
            app_handle, client_arc, kind, dest, dest_ssid, src, src_ssid, digis, control, info,
            frame_type, src_c_bit,
        )
        .await;
        return;
    }

    // Run the connected-mode state machine
    run_state_machine(
        app_handle, client_arc, dest, dest_ssid, src, src_ssid, control, info, frame_type, digis,
        src_c_bit, None,
    )
    .await;
}

/// Find the server pool slot holding a session for this exact LINK:
/// `(src, src_ssid) → (dest, dest_ssid)`. Both ends are part of the key
/// because one station can legitimately be connected to the board AND to the
/// operator's callsign at the same time — keying on the source alone made the
/// second connect look like a re-establish of the first.
pub(crate) fn server_slot_for(
    sessions: &[Option<Ax25Session>],
    src: &str,
    src_ssid: u8,
    dest: &str,
    dest_ssid: u8,
) -> Option<usize> {
    sessions.iter().position(|s| {
        s.as_ref().is_some_and(|x| {
            x.remote == src
                && x.remote_ssid == src_ssid
                && x.local_call == dest
                && x.local_ssid == dest_ssid
        })
    })
}

/// Does the operator-callsign chat listener own this destination?
///
/// `client_owns_src` suppresses the listener when a C-tab already has a live
/// session with this source — otherwise an outbound connect's own replies
/// (addressed to our callsign) would be stolen by the listener.
fn chat_target(
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    dest: &str,
    dest_ssid: u8,
    client_owns_src: bool,
) -> Option<ServerKind> {
    if client_owns_src {
        return None;
    }
    match crate::kernel::output::chat_gate(app_handle.as_ref()) {
        Some((call, ssid)) if dest == call && dest_ssid == ssid => Some(ServerKind::Chat),
        _ => None,
    }
}

/// Is any C-tab session live with this source? (Pure — unit-testable.)
///
/// "Live" means any state but Disconnected, so the check also covers the
/// AwaitingConnect window right after we send SABM — which is exactly when the
/// remote's UA arrives.
pub(crate) fn client_session_owns(sessions: &[Ax25Session], src: &str, src_ssid: u8) -> bool {
    sessions.iter().any(|s| {
        s.remote == src && s.remote_ssid == src_ssid && s.state != Ax25ConnState::Disconnected
    })
}

/// First C-tab with nothing on it — no live session and no chat listener
/// already bound to it. This is the "next available connected-mode tab".
fn free_chat_tab(c: &TcpClient) -> Option<usize> {
    pick_free_chat_tab(&c.info.sessions, &c.bbs.server_sessions)
}

/// Pure tab picker (unit-testable without a live `TcpClient`).
pub(crate) fn pick_free_chat_tab(
    sessions: &[Ax25Session],
    pool: &[Option<Ax25Session>],
) -> Option<usize> {
    let bound: Vec<usize> = pool
        .iter()
        .flatten()
        .filter(|s| s.is_chat())
        .map(|s| s.tab)
        .collect();
    (0..sessions.len())
        .find(|t| sessions[*t].state == Ax25ConnState::Disconnected && !bound.contains(t))
}

/// Refuse an inbound chat connect with a readable reason.
///
/// AX.25's DM carries no text, so a bare refuse leaves the caller staring at
/// "busy/disconnected" with no explanation. Instead: UA (accept), one I-frame
/// with the reason, then DISC — the caller's terminal prints the line and
/// then drops the link.
async fn refuse_chat_busy(
    c: &mut TcpClient,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    dest: &str,
    dest_ssid: u8,
    src: &str,
    src_ssid: u8,
    digis: &[(String, u8, bool)],
) {
    let via: Vec<String> = digis
        .iter()
        .map(|(d, s, _)| ax25::fmt_call(d, *s))
        .collect();
    let ua = ax25::build_ax25_frame(
        src,
        src_ssid,
        dest,
        dest_ssid,
        ax25::UA,
        0xF0,
        &[],
        &via,
        false,
    );
    emit_tx_frame(app_handle.as_ref(), &ua);
    send_frame_logged(c, &ua).await;

    let info = ax25::normalize_linpac_text(crate::kernel::session::CHAT_BUSY_TEXT);
    let iframe = ax25::build_iframe(src, src_ssid, dest, dest_ssid, 0, 0, &info, &via);
    emit_tx_frame(app_handle.as_ref(), &iframe);
    send_frame_logged(c, &iframe).await;

    // Small gap so the caller's stack processes (and prints) the text before
    // the disconnect lands. No session exists to supervise the retransmission,
    // so this is deliberately fire-and-forget.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let disc = ax25::build_ax25_frame(
        src,
        src_ssid,
        dest,
        dest_ssid,
        ax25::DISC,
        0xF0,
        &[],
        &via,
        false,
    );
    emit_tx_frame(app_handle.as_ref(), &disc);
    send_frame_logged(c, &disc).await;
}

/// Announce a direct-chat listener session to the UI so its C-tab lights up.
/// Called after the state machine has accepted the SABM (state → Connected).
async fn emit_chat_connected(
    client_arc: &Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) {
    let c = client_arc.lock().await;
    let Some(s) = c.session_ref(loc) else {
        return;
    };
    if !s.is_chat() || s.state != Ax25ConnState::Connected {
        return;
    }
    app_handle.emit(
        "session-connected",
        serde_json::json!({
            "tab": s.tab,
            "remote": ax25::fmt_call(&s.remote, s.remote_ssid),
            "incoming": true,
        }),
    );
}

#[allow(clippy::too_many_arguments)]
/// Route an inbound frame addressed to one of the listeners (KISS mode).
///
/// Server sessions live in the `server_sessions` pool and ride the SAME
/// kernel state machine as the C-tabs (`run_state_machine` with
/// `SessionLoc::Server(i)`). The kernel state-0 SABM accept (A4) handles
/// UA + banner/prompt (board) or UA + tab (chat); the kernel handles
/// everything after that (I-frame ACK/retransmit, REJ/RR, T1/T2/T3,
/// DISC teardown).
async fn route_server_frame(
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    client_arc: &Arc<Mutex<TcpClient>>,
    kind: ServerKind,
    dest: &str,
    dest_ssid: u8,
    src: &str,
    src_ssid: u8,
    digis: &[(String, u8, bool)],
    control: u8,
    info: &[u8],
    frame_type: &str,
    src_c_bit: bool,
) {
    let is_sabm = crate::ax25::is_sabm_ctl(control);
    let mut c = client_arc.lock().await;

    // Reap finished listener sessions first: an own-DISC that was confirmed
    // (or a timeout teardown) leaves a dead session holding a pool slot and a
    // C-tab. A session with no remote never carries traffic, so it is safe to
    // drop — the peer's next SABM creates a fresh one.
    for slot in c.bbs.server_sessions.iter_mut() {
        let dead = slot
            .as_ref()
            .is_some_and(|s| s.state == Ax25ConnState::Disconnected && s.remote.is_empty());
        if dead {
            *slot = None;
        }
    }

    // Resolve the pool slot for this link (one session per connected user).
    let slot = server_slot_for(&c.bbs.server_sessions, src, src_ssid, dest, dest_ssid);

    if is_sabm {
        if let Some(i) = slot {
            // Re-establish (or re-accept after teardown): the kernel handles
            // SABM in Connected (UA + reset) and in state 0 via A4.
            let loc = SessionLoc::Server(i);
            drop(c);
            run_state_machine(
                app_handle,
                client_arc,
                dest,
                dest_ssid,
                src,
                src_ssid,
                control,
                info,
                frame_type,
                digis,
                src_c_bit,
                Some(loc),
            )
            .await;
            // A4's state-0 accept sends UA but can't spawn keepalive (no
            // client_arc in the handler) — do it here so T3 idle supervision
            // works.
            if kind == ServerKind::Chat {
                emit_chat_connected(client_arc, loc, app_handle).await;
            }
            ensure_server_keepalive(client_arc, loc, app_handle).await;
            return;
        }

        // Capacity: the shared pool (what supervises the link) AND, for a
        // chat listener, a free C-tab (where the operator talks). Either
        // limit exhausted ⇒ refuse.
        let chat_tab = if kind == ServerKind::Chat {
            free_chat_tab(&c)
        } else {
            None
        };
        let pool_full = c.bbs.server_sessions.iter().all(|s| s.is_some());
        let capped = pool_full || (kind == ServerKind::Chat && chat_tab.is_none());

        if capped {
            crate::commands::log_line(&format!(
                "{}: connect from {}-{} refused (all connections busy)",
                if kind == ServerKind::Chat {
                    "Direct chat"
                } else {
                    "Message board"
                },
                src,
                src_ssid
            ));
            if kind == ServerKind::Chat {
                // The caller is told why, then disconnected.
                refuse_chat_busy(&mut c, app_handle, dest, dest_ssid, src, src_ssid, digis).await;
                return;
            }
            // Board: DM (kernel: no listener capacity). Answer as the BOARD
            // callsign (the frame was addressed to it) and preserve the digi
            // path so the peer behind digis receives it.
            let via: Vec<String> = digis
                .iter()
                .map(|(d, s, _)| ax25::fmt_call(d, *s))
                .collect();
            let dm_control = if control & 0x10 != 0 { 0x1F } else { 0x0F };
            let dm_frame = ax25::build_ax25_frame(
                src,
                src_ssid,
                &c.bbs.callsign,
                c.bbs.ssid,
                dm_control,
                0xF0,
                &[],
                &via,
                false,
            );
            emit_tx_frame(app_handle.as_ref(), &dm_frame);
            send_frame_logged(&mut c, &dm_frame).await;
            return;
        }

        // Room — create the Server-role session in state 0; the kernel
        // accept (A4) sends UA, records heard, and queues either the board
        // banner + prompt or the chat tab's connected event.
        let Some(free) = c.bbs.server_sessions.iter().position(|s| s.is_none()) else {
            // Unreachable: `capped` above returns when the pool is full, so a
            // free slot always exists here. Stay graceful rather than panic if
            // that guard ever moves.
            crate::commands::log_line("BBS: SABM accepted but no free pool slot");
            return;
        };
        let digi_calls: Vec<String> = digis
            .iter()
            .map(|(d, s, _)| ax25::fmt_call(d, *s))
            .collect();
        let mut sess = Ax25Session::new(chat_tab.unwrap_or(0));
        sess.role = SessionRole::Server;
        sess.kind = kind;
        sess.local_call = dest.to_string();
        sess.local_ssid = dest_ssid;
        sess.remote = src.to_string();
        sess.remote_ssid = src_ssid;
        sess.digis = digi_calls.clone();
        sess.loc = SessionLoc::Server(free);
        sess.max_packet_size = c.ax25.max_packet_size;
        sess.state = Ax25ConnState::Disconnected; // state 0 — A4 accepts the SABM
        sess.last_rx_time = Some(std::time::Instant::now());
        match kind {
            ServerKind::Board => {
                sess.invisible = true;
                sess.link_external = false;
                let mut engine = crate::bbs::BbsSession::new(src);
                engine.path = digi_calls;
                sess.bbs = Some(engine);
                crate::commands::log_line(&format!(
                    "Message board: {} connected to board callsign ({} of {} users)",
                    src,
                    c.bbs.server_sessions.iter().flatten().count() + 1,
                    crate::bbs_link::MAX_BBS_SESSIONS
                ));
            }
            ServerKind::Chat => {
                // Visible in a C-tab, no engine: plain text both ways.
                sess.invisible = false;
                sess.link_external = false;
                sess.bbs = None;
                crate::commands::log_line(&format!(
                    "Direct chat: {}-{} connected to {}-{} on C{}",
                    src,
                    src_ssid,
                    dest,
                    dest_ssid,
                    sess.tab + 1
                ));
            }
        }
        let loc = SessionLoc::Server(free);
        c.bbs.server_sessions[free] = Some(sess);
        drop(c);
        run_state_machine(
            app_handle,
            client_arc,
            dest,
            dest_ssid,
            src,
            src_ssid,
            control,
            info,
            frame_type,
            digis,
            src_c_bit,
            Some(loc),
        )
        .await;
        if kind == ServerKind::Chat {
            emit_chat_connected(client_arc, loc, app_handle).await;
        }
        ensure_server_keepalive(client_arc, loc, app_handle).await;
        return;
    }

    // Non-SABM frame for a live listener session.
    if let Some(i) = slot {
        // Data / supervision for a live session — kernel handles it.
        let loc = SessionLoc::Server(i);
        drop(c);
        run_state_machine(
            app_handle,
            client_arc,
            dest,
            dest_ssid,
            src,
            src_ssid,
            control,
            info,
            frame_type,
            digis,
            src_c_bit,
            Some(loc),
        )
        .await;
        return;
    }
    // A connected remote's traffic finding no session means something tore
    // the link down — log it (matches old bbs_link behavior).
    crate::commands::log_line(&format!(
        "{}: traffic from {}-{} with no live session (link torn down?)",
        if kind == ServerKind::Chat {
            "Direct chat"
        } else {
            "Message board"
        },
        src,
        src_ssid
    ));
}

/// Ensure a Connected server (board) session has a running T3 keepalive.
///
/// A4's state-0 accept sends UA + queues the banner but can't spawn the
/// keepalive task (the handler has no client_arc). The old bbs_link spawned
/// keepalive on connect (line 296); without it, an idle board user would
/// never be probed after T3 and the session would sit silently.
async fn ensure_server_keepalive(
    client_arc: &Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) {
    let mut c = client_arc.lock().await;
    let Some(s) = c.session_ref(loc) else {
        return;
    };
    if s.state != Ax25ConnState::Connected || s.keepalive_handle.is_some() {
        return;
    }
    let handle = spawn_keepalive(client_arc.clone(), loc, app_handle);
    if let Some(s) = c.session_mut(loc) {
        s.keepalive_handle = Some(handle);
    }
}
