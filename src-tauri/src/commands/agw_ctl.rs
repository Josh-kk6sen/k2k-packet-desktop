// ── Command layer: AGWPE ───────────────────────────────────
//
// The AGWPE server owns the AX.25 stack; these are the frame handlers it
// calls back into, plus the connect/teardown bodies.

use super::*;

#[allow(clippy::too_many_arguments)]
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

    app_handle.emit("tnc-connected", serde_json::json!({ "id": id }));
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
pub(crate) async fn on_agw_connected(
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
                            .bbs
                            .server_sessions
                            .iter()
                            .flatten()
                            .any(|s| s.is_chat() && s.tab == *t)
                });
                let free = c.bbs.server_sessions.iter().position(|s| s.is_none());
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
                c.bbs.server_sessions[free] = Some(sess);
                log_line(&format!(
                    "Direct chat: {} connected to {} on C{} (AGWPE)",
                    remote,
                    agw::fmt_display_call(&op.0, op.1),
                    tab + 1
                ));
                drop(c);
                app_handle.emit(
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
        if !c.bbs.enabled {
            log_line(&format!(
                "Message board: listener for {} active (settings picked up mid-session)",
                ct_base
            ));
            c.refresh_bbs_setup(app_handle);
        }
        let busy =
            c.bbs.server_sessions.iter().flatten().count() >= crate::bbs_link::MAX_BBS_SESSIONS;
        if busy {
            // No capacity — tell Direwolf to drop the link
            log_line(&format!(
                "Message board: connect from {} refused ({} users max)",
                remote,
                crate::bbs_link::MAX_BBS_SESSIONS
            ));
            let d =
                agw::build_disconnect(0, &c.bbs.callsign, c.bbs.ssid, &remote_call, remote_ssid);
            let _ = send_agw_frame(&mut c, &d).await;
            return;
        }
        let free = c
            .bbs
            .server_sessions
            .iter()
            .position(|s| s.is_none())
            .unwrap();
        log_line(&format!(
            "Message board: {} connected to board callsign ({} of {} users)",
            remote,
            c.bbs.server_sessions.iter().flatten().count() + 1,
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
        sess.max_packet_size = c.ax25.max_packet_size;
        sess.state = session::Ax25ConnState::Connected;
        sess.loc = session::SessionLoc::Server(free);
        sess.last_rx_time = Some(std::time::Instant::now());
        c.bbs.server_sessions[free] = Some(sess);
        if let Some(store) = c.bbs.store.as_mut() {
            store.record_heard(&remote_call);
        }
        let banner: Vec<String> = {
            let session::TcpClient { bbs, .. } = &mut *c;
            let session::BbsRuntime {
                server_sessions,
                store: bbs_store,
                cfg: bbs_cfg,
                ..
            } = bbs;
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
        for packed in session::pack_bbs_lines(&banner, c.ax25.max_packet_size) {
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
        app_handle.emit(
            "session-connected",
            serde_json::json!({
                "tab": tab, "remote": remote_call, "remote_ssid": remote_ssid,
            }),
        );
    }
}

/// RSP_DATA — connected-mode data from Direwolf's AX.25 stack.
pub(crate) async fn on_agw_data(
    frame: &agw::AgwFrame,
    client: &Arc<Mutex<session::TcpClient>>,
    app_handle: &crate::app::Out,
    tab_map: &mut [agw::TabMapping],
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
                    c.bbs.server_sessions[i].as_ref().map(|s| s.tab)
                };
                if let Some(tab) = tab {
                    app_handle.emit(
                        "session-iframe",
                        serde_json::json!({ "tab": tab, "text": text, "ns": 0 }),
                    );
                    if session::is_bell_command(&text) {
                        app_handle.emit("chat-bell", serde_json::json!({ "tab": tab }));
                    }
                }
                return;
            }
        }
    }

    let bbs_i = {
        let c = client.lock().await;
        if !dest_is_board(
            c.bbs.enabled,
            &c.bbs.callsign,
            c.bbs.ssid,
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
            let session::TcpClient { bbs, .. } = &mut *c;
            let session::BbsRuntime {
                server_sessions,
                store: bbs_store,
                cfg: bbs_cfg,
                ..
            } = bbs;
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
                let s = c.bbs.server_sessions[i].as_ref().unwrap();
                (s.remote.clone(), s.remote_ssid)
            };
            let d = agw::build_disconnect(0, &c.bbs.callsign, c.bbs.ssid, &remote, remote_ssid);
            let _ = send_agw_frame(&mut c, &d).await;
            c.bbs.server_sessions[i] = None;
            return;
        }
        // Pack reply lines to the session's max packet size (KPC-3P style,
        // same as the KISS path — one AGW 'D' frame per packed chunk).
        for packed in {
            let c = client.lock().await;
            let limit = c.bbs.server_sessions[i]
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
            app_handle.emit(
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
pub(crate) async fn on_agw_disconnected(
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
        c.bbs.server_sessions[i] = None;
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
            let tab = c.bbs.server_sessions[i].as_ref().map(|s| s.tab);
            c.bbs.server_sessions[i] = None;
            drop(c);
            if let Some(tab) = tab {
                app_handle.emit(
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
            app_handle.emit(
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
                    app_handle.emit(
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
pub(crate) fn on_agw_register_result(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    let success = frame.data.first().copied().unwrap_or(0) == 1;
    if success {
        app_handle.emit(
            "system-message",
            serde_json::json!({
                "text": format!("AGW registered: {}", frame.call_from.trim()),
            }),
        );
    }
}

/// RSP_UNPROTO_MON / RSP_INFO_MON / RSP_SUPER_MON — frames heard on
/// channel. Parsed from the AGWPE verbose-monitor header.
pub(crate) async fn on_agw_monitor(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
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
pub(crate) async fn on_agw_own_tx(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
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
pub(crate) fn on_agw_error(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    let err = String::from_utf8_lossy(&frame.data).to_string();
    app_handle.emit(
        "system-message",
        serde_json::json!({ "text": format!("AGW: {}", err) }),
    );
}

/// RSP_MONITOR_RAW — OpenTNC's raw monitor frame.
///
/// Carries one whole AX.25 frame preceded by a one-byte port number, sent for
/// everything the radio port sees: frames heard on the air *and* our own
/// transmissions (the firmware monitors outgoing packets too, so our sent
/// frames appear here without any app-side echo). Direwolf has no equivalent —
/// it uses the verbose text monitor kinds instead.
///
/// Rendered through the same path the KISS reader uses, but monitor-only: an
/// inbound frame addressed to us already arrives as `RSP_DATA`, so routing the
/// monitor copy as well would process it twice.
fn on_agw_raw_monitor(frame: &agw::AgwFrame, app_handle: &crate::app::Out) {
    // Drop the leading port byte; the rest is a raw AX.25 frame.
    if frame.data.len() < 2 {
        return;
    }
    crate::session::process_monitored_frame(&frame.data[1..], &super::out_handle(app_handle));
}

/// Route an incoming AGWPE frame to the handler for its kind.
pub(crate) async fn route_agw_frame(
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
        agw::RSP_MONITOR_RAW => on_agw_raw_monitor(frame, app_handle),
        agw::RSP_ERROR => on_agw_error(frame, app_handle),
        // A kind this build doesn't handle (new AGWPE response, version
        // mismatch) — log it so missing frames are diagnosable instead
        // of silently vanishing.
        _ => log::warn!("AGW: unhandled frame kind {:?}", frame.kind),
    }
}

// ── AGW Send Frame ─────────────────────────────────────

pub(crate) async fn send_agw_frame(
    client: &mut session::TcpClient,
    data: &[u8],
) -> Result<(), String> {
    let w = client.writer()?;
    w.write_all(data)
        .await
        .map_err(|e| format!("Send failed: {}", e))
}

// ── AGW Message Board helpers ──────────────────────────

/// Find the BBS session whose call pair matches an AGW frame's
/// call_from/call_to (one side is the board callsign, the other the
/// session's remote). Compares base callsign + SSID.
pub(crate) fn agw_bbs_slot(
    c: &session::TcpClient,
    call_from: &str,
    call_to: &str,
) -> Option<usize> {
    if !c.bbs.enabled {
        return None;
    }
    let (cf, cfs) = agw::parse_callsign_ssid(call_from.trim());
    let (ct, cts) = agw::parse_callsign_ssid(call_to.trim());
    c.bbs.server_sessions.iter().position(|s| {
        s.as_ref().is_some_and(|x| {
            let bbs_matches = |base: &str, ss: u8| base == c.bbs.callsign && ss == c.bbs.ssid;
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
pub(crate) fn agw_outbound_owns(sessions: &[session::Ax25Session], base: &str, ssid: u8) -> bool {
    sessions.iter().any(|s| {
        s.state != session::Ax25ConnState::Disconnected && s.remote == base && s.remote_ssid == ssid
    })
}

/// Server-pool slot for a direct-chat link: the pair (remote, operator
/// callsign) in either direction. Only chat sessions match — board sessions
/// are found by `agw_bbs_slot`.
pub(crate) fn agw_chat_slot(
    c: &session::TcpClient,
    call_from: &str,
    call_to: &str,
    op: &(String, u8),
) -> Option<usize> {
    let (cf, cfs) = agw::parse_callsign_ssid(call_from.trim());
    let (ct, cts) = agw::parse_callsign_ssid(call_to.trim());
    c.bbs.server_sessions.iter().position(|s| {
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
pub(crate) fn dest_is_board(
    bbs_enabled: bool,
    bbs_call: &str,
    bbs_ssid: u8,
    call_to: &str,
) -> bool {
    if !bbs_enabled {
        return false;
    }
    let (ct, cts) = agw::parse_callsign_ssid(call_to.trim());
    ct == bbs_call && cts == bbs_ssid
}

/// Send one BBS output line as an AGW data frame from the board callsign,
/// with an unproto-monitor echo (AGW mode has no KISS TX echo).
pub(crate) async fn agw_bbs_send_line(
    c: &mut session::TcpClient,
    i: usize,
    line: &str,
    app_handle: &crate::app::Out,
) {
    let Some(s) = c.bbs.server_sessions.get(i).and_then(|o| o.as_ref()) else {
        return;
    };
    let (remote, remote_ssid) = (s.remote.clone(), s.remote_ssid);
    let mut text = line.to_string();
    text.push_str("\r\n");
    let frame = agw::build_data(
        0,
        &c.bbs.callsign,
        c.bbs.ssid,
        &remote,
        remote_ssid,
        text.as_bytes(),
    );
    if send_agw_frame(c, &frame).await.is_err() {
        return;
    }
    let src_label = agw::fmt_display_call(&c.bbs.callsign, c.bbs.ssid);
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
            .bbs
            .server_sessions
            .get(i)
            .and_then(|o| o.as_ref())
            .map(|s| s.tab);
        c.bbs.server_sessions[i] = None;
        drop(c);
        if let Some(t) = tab_no {
            app_handle.emit(
                "session-disconnected",
                serde_json::json!({ "tab": t, "reason": "Disconnect requested" }),
            );
        }
        return Ok(());
    }

    c.info.sessions[tab].state = session::Ax25ConnState::Disconnected;
    c.info.sessions[tab].remote.clear();
    c.info.sessions[tab].pending_ns = None;

    Ok(())
}

// ── AGW Send UI Frame ───────────────────────────────────

/// Disconnect from the AGWPE server.
pub async fn agw_disconnect_server_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    id: String,
) -> Result<(), String> {
    // Explicit teardown: keep the auto-connect supervisor hands-off.
    state.set_autoconnect_suppressed(true).await;
    // An OpenTNC in AGWPE mode reaches its teardown through here (its protocol
    // is OPEN_TNC but it speaks AGWPE), so the serial TNC must be returned to its
    // command console here too — otherwise it is left stuck in AGWPE and the
    // next KISS session's frames are silently swallowed.
    crate::commands::link_ctl::free_serial_tnc(state, &id).await;
    let found = remove_connection_by_id(state, &id).await;
    if !found {
        return Err("Connection not found".to_string());
    }
    app_handle.emit(
        "tnc-disconnected",
        serde_json::json!({ "id": id, "reason": "operator" }),
    );
    log_line(&format!("AGWPE link closed by operator: {id}"));
    Ok(())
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
