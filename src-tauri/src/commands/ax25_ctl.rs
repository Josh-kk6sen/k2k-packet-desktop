// ── Command layer: AX.25 sessions ──────────────────────────
//
// Connected-mode bodies: connect, send I/UI frames, disconnect, retry. The
// state machine itself lives in kernel/session.rs.

use super::*;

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
        app_handle.emit(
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

    Ok(())
}

// ── AX.25 Send I-Frame ──────────────────────────────────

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
    let t1_ms = c.ax25.t1_ms;
    let n2_max = c.ax25.n2_max;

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
        app_handle.emit(
            "session-sent",
            serde_json::json!({
                "tab": tab,
                "text": text,
            }),
        );
    }

    // Show retry countdown immediately (not after first T1 timeout)
    if !invisible {
        app_handle.emit(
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

    Ok(())
}

// ── AX.25 Disconnect (DISC) ─────────────────────────────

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
        app_handle.emit(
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

    Ok(())
}

// ── AX.25 Send UI Frame ─────────────────────────────────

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

    app_handle.emit(
        "ui-sent",
        serde_json::json!({
            "dest": dest,
            "text": text,
            "radio_header": radio_header,
            "raw_kiss": raw_kiss,
        }),
    );

    Ok(())
}

// ── KISS Disconnect ─────────────────────────────────────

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
        app_handle.emit(
            "session-connecting",
            serde_json::json!({ "tab": tab, "remote": remote, "remote_ssid": remote_ssid }),
        );
    }

    Ok(())
}

// ── AGW Send Connected Data ──────────────────────────────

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
        app_handle.emit(
            "session-sent",
            serde_json::json!({ "tab": tab, "text": text }),
        );
    }
    Ok(())
}

// ── AGW Disconnect Session ──────────────────────────────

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

    Ok(())
}

// ── AGW Disconnect from Server ──────────────────────────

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
        // Read T1 and N2 from the client's configured values, plus the tab's
        // label for the retry indicator.
        let (t1_ms, n2_max, invisible, label) = {
            let c = client_arc.lock().await;
            let (inv, lab) = match c.session_ref(loc) {
                Some(s) => (s.invisible, ax25::fmt_call(&s.remote, s.remote_ssid)),
                None => (true, String::new()),
            };
            (c.ax25.t1_ms, c.ax25.n2_max, inv, lab)
        };
        // DISC option C: fire exactly ONE best-effort backup (2 total), then
        // give up locally right after. SABM keeps the full N2 cycle.
        let force_after_send = matches!(target, RetryTarget::Disc);
        let ceiling = if force_after_send { 1 } else { n2_max };
        // Show the retry/ACK indicator straight away (same as the I-frame send
        // path): a connect attempt that has not retried yet otherwise looks
        // like "it tried once and stopped", with no sign a T1 timer is running.
        if !invisible {
            app_handle.emit(
                "session-retry",
                serde_json::json!({
                    "tab": loc.index(),
                    "retry": 1,
                    "max": ceiling,
                    "text": label.clone(),
                    "t1_ms": t1_ms,
                }),
            );
        }
        // The caller already put the first frame on the air, so it counts as
        // attempt 1. N2 ("Max Retries") caps how many frames go out: the tick
        // that exhausts it gives up WITHOUT keying the transmitter, because a
        // frame sent on that tick could never be answered — the timeout is
        // declared in the same instant. The last real attempt always gets its
        // full T1 window first.
        //
        // DISC is the exception: one best-effort backup, then give up locally
        // right after (unchanged).
        let mut attempts: u8 = 1;
        loop {
            let delay_ms = if attempts == 1 {
                t1_ms
            } else {
                session::kernel_t1_ms(t1_ms, attempts.saturating_sub(1))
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
            if !force_after_send && attempts >= ceiling {
                // Retry budget spent and the last attempt went unanswered.
                let Some(s) = c.session_mut(loc) else {
                    break;
                };
                s.state = session::Ax25ConnState::Disconnected;
                s.pending_ns = None;
                if !s.invisible {
                    app_handle.emit(
                        "session-disconnected",
                        serde_json::json!(
                        {"tab": loc.index(), "reason": target.timeout_reason()}),
                    );
                }
                break;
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
            attempts += 1;
            if force_after_send {
                // Give up locally right after the single backup DISC.
                let Some(s) = c.session_mut(loc) else {
                    break;
                };
                s.state = session::Ax25ConnState::Disconnected;
                s.pending_ns = None;
                if !s.invisible {
                    app_handle.emit(
                        "session-disconnected",
                        serde_json::json!(
                        {"tab": loc.index(), "reason": target.timeout_reason()}),
                    );
                }
                break;
            }
            // That attempt is now on the air: show its T1 window counting down.
            // The window for the attempt just sent is the wait before the next
            // one, which is exactly what the next loop iteration sleeps.
            let invisible_now = c.session_ref(loc).map(|s| s.invisible).unwrap_or(true);
            if !invisible_now {
                app_handle.emit(
                    "session-retry",
                    serde_json::json!({
                        "tab": loc.index(),
                        "retry": attempts,
                        "max": ceiling,
                        "text": label.clone(),
                        "t1_ms": session::kernel_t1_ms(t1_ms, attempts.saturating_sub(1)),
                    }),
                );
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

#[allow(clippy::too_many_arguments)]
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
        // OpenTNC: device path rides in `host`, baud in `port` (as with SERIAL).
        // The transport mode is read from settings so the generic entry point
        // (API callers / auto-connect) needs no extra argument.
        session::Protocol::OPEN_TNC => {
            let mode = out_handle(&app_handle)
                .load_settings()
                .ok()
                .flatten()
                .map(|s| match s.open_tnc_mode {
                    crate::settings::OpenTncMode::Agwpe => "AGWPE",
                    crate::settings::OpenTncMode::Kiss => "KISS",
                })
                .unwrap_or("AGWPE")
                .to_string();
            opentnc_connect_impl(
                state,
                app_handle,
                id,
                label,
                host,
                port as u32,
                callsign,
                ssid,
                mode,
            )
            .await
        }
    }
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
