// ── BBS engine feeding ─────────────────────────────────────────────
//
// Part of the `kernel::session` module (split for readability). Re-exported
// by the module root, so `crate::session::X` resolves exactly as before.

use super::*;

/// Default max octets per I-frame info field (AX.25 spec: 256; keep headroom
/// for the CRLF terminator and TNC quirkiness). The user-configurable
/// "Max Packet Size" message-board setting overrides this per-client.
pub(crate) const BBS_MAX_INFO: usize = 250;

/// Send the next queued output chunk once the window frees (window-1).
///
/// Window-1 rule: send at most ONE frame per ACK — sending sets the window
/// busy again, so this always transmits a single chunk and returns (the
/// name keeps that contract explicit). Server sessions populate
/// `pending_out` (multi-line engine replies); C-tabs never do, so this is a
/// no-op for them (byte-identical client path).
pub(crate) async fn send_one_output_chunk(
    c: &mut TcpClient,
    client_arc: &Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    my_callsign: &str,
    my_ssid: u8,
) {
    let (chunk, remote, remote_ssid, digis, ns, nr) = {
        let Some(s) = c.session_ref(loc) else {
            return;
        };
        if s.pending_ns.is_some() || s.remote_busy {
            return; // window still busy, or peer RNR — wait for next ACK
        }
        let Some(chunk) = s.pending_out.front().cloned() else {
            return;
        };
        (
            chunk,
            s.remote.clone(),
            s.remote_ssid,
            s.digis.clone(),
            s.ns,
            s.nr,
        )
    };
    // Pop before sending so a failed TNC write can't wedge the queue (the
    // link is dying anyway — same as the old pre-queue behavior).
    if let Some(s) = c.session_mut(loc) {
        s.pending_out.pop_front();
    }
    // Send one I-frame with the current N(S)/N(R) (kernel build_iframe,
    // linpac line-termination like the C-tab send path).
    let info_bytes = ax25::normalize_linpac_text(&chunk);
    let frame = ax25::build_iframe(
        &remote,
        remote_ssid,
        my_callsign,
        my_ssid,
        ns,
        nr,
        &info_bytes,
        &digis,
    );
    // Emit BEFORE sending (every kernel path + the old bbs_link do this):
    // the monitor shows frames even if the TNC write later fails — the
    // ground truth for "the board tried to send".
    emit_tx_frame(app_handle.as_ref(), &frame);
    let _ = kiss::send_kiss(c, &frame).await;
    // Window-1 pending state (kernel store_pending_iframe semantics):
    // advance N(S), remember the text for T1 retransmit.
    if let Some(s) = c.session_mut(loc) {
        s.pending_ns = Some(ns);
        s.pending_text = chunk;
        s.last_send_time = Some(std::time::Instant::now());
        s.ns = (ns + 1) & 0x07;
    }
    // Arm the T1 recovery timer for the new outstanding frame (kernel
    // ax25_kick → start_t1timer).
    ensure_recovery_timer(c, client_arc, loc, app_handle);
}

/// Pure core: feed received text into the session's BBS engine (server
/// sessions) and get back the reply lines + hangup flag. No I/O.
///
/// Shared by BOTH link kinds — the KISS transport wrapper
/// (`feed_server_engine`) and the AGW path (`commands::on_agw_data`) both
/// call this. It accumulates text in `rx_buffer`, splits complete lines on
/// CR/LF, runs each through `handle_line` with the board's store/config,
/// and returns the reply lines + hangup flag. Only the output transport
/// differs after this point (KISS → pending_out/send_one_output_chunk,
/// AGW → agw_bbs_send_line) — ONE feed implementation, per the merge plan.
pub(crate) fn run_engine_lines(
    session: &mut Ax25Session,
    store: &mut crate::bbs::BbsStore,
    cfg: &crate::bbs::BbsConfig,
    text: &str,
) -> (Vec<String>, bool) {
    let Some(engine) = session.bbs.as_mut() else {
        return (Vec::new(), false);
    };
    session.rx_buffer.push_str(text);
    // Guard against unbounded growth on a partial line: a remote station can
    // stream data with no newline indefinitely. Once the accumulated text
    // passes a working max, force-flush it as a line so memory stays bounded
    // and the session keeps making progress.
    const MAX_RX_BUFFER: usize = 8192;
    if session.rx_buffer.len() > MAX_RX_BUFFER {
        session.rx_buffer = session
            .rx_buffer
            .split_off(session.rx_buffer.len() - MAX_RX_BUFFER);
    }
    let mut out_lines: Vec<String> = Vec::new();
    let mut hangup = false;
    loop {
        let line = match session.rx_buffer.find(['\r', '\n']) {
            Some(idx) => {
                let l = session.rx_buffer[..idx].to_string();
                session.rx_buffer.drain(..=idx);
                l
            }
            None => break,
        };
        let reply = engine.handle_line(&line, store, cfg);
        if reply.hangup {
            hangup = true;
        }
        for l in reply.lines {
            out_lines.push(l);
        }
        if hangup {
            break;
        }
    }
    // Command-menu prompt: the Python main() prints it before each input
    // read, so every reply that leaves the engine at the command menu is
    // followed by it (KISS and AGW both — ONE implementation). While
    // composing a message `at_command()` is false and the sub-prompts
    // (To / Subject / body) are enough; a menu prompt would be noise.
    if !hangup && engine.at_command() {
        out_lines.push(engine.prompt(cfg));
    }
    (out_lines, hangup)
}

/// Feed one I-frame's text into the session's BBS engine (server sessions).
///
/// Generalized from the old bbs_link engine feed: accumulate the text in
/// `rx_buffer`, split complete lines, run each through `handle_line`, and
/// queue the reply lines + prompt into `pending_out` (chunked, window-1).
/// On `BbsReply.hangup` (B(ye)) the farewell lines are sent as a burst,
/// then DISC is sent and the pool slot is cleared — the old bbs_link
/// teardown behavior.
///
/// The line-split + handle_line core is shared with the AGW board path
/// (`crate::commands::on_agw_data` → `run_engine_lines`) — ONE engine
/// feed for both link kinds; only the output transport differs (KISS:
/// pending_out/drain, AGW: agw_bbs_send_line).
pub(crate) async fn feed_server_engine(
    c: &mut TcpClient,
    client_arc: &Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    text: &str,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    my_callsign: &str,
    my_ssid: u8,
) {
    let SessionLoc::Server(i) = loc else {
        return;
    };
    let (remote, remote_ssid, digis, ns, nr, out_lines, hangup) = {
        let TcpClient { bbs, .. } = &mut *c;
        let BbsRuntime {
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
        let (out_lines, hangup) = run_engine_lines(s, store, bbs_cfg, text);
        (
            s.remote.clone(),
            s.remote_ssid,
            s.digis.clone(),
            s.ns,
            s.nr,
            out_lines,
            hangup,
        )
    };

    if hangup {
        // B(ye) — farewell burst, then DISC and free the slot (the old
        // bbs_link teardown: fire-and-forget, no recovery pass for text
        // about to be disconnected).
        crate::commands::log_line(&format!(
            "Message board: {} disconnected (link closed)",
            remote
        ));
        // ns is the session's send-sequence counter; advance it per farewell
        // frame as we transmit the burst.
        let mut next_ns = ns;
        let max_pkt = c.bbs.server_sessions[i]
            .as_ref()
            .map(|s| s.max_packet_size)
            .unwrap_or(BBS_MAX_INFO);
        for packed in pack_bbs_lines(&out_lines, max_pkt) {
            let info_bytes = ax25::normalize_linpac_text(&packed);
            let frame = ax25::build_iframe(
                &remote,
                remote_ssid,
                my_callsign,
                my_ssid,
                next_ns,
                nr,
                &info_bytes,
                &digis,
            );
            emit_tx_frame(app_handle.as_ref(), &frame);
            let _ = kiss::send_kiss(c, &frame).await;
            next_ns = (next_ns + 1) & 0x07;
        }
        let disc = ax25::build_disc(&remote, remote_ssid, my_callsign, my_ssid, &digis);
        emit_tx_frame(app_handle.as_ref(), &disc);
        let _ = kiss::send_kiss(c, &disc).await;
        // Free the slot + abort timers (old teardown_bbs_session).
        if let Some(s) = c.bbs.server_sessions.get_mut(i) {
            if let Some(h) = s.as_mut().and_then(|x| x.keepalive_handle.take()) {
                h.abort();
            }
            if let Some(h) = s.as_mut().and_then(|x| x.retry_handle.take()) {
                h.abort();
            }
        }
        c.bbs.server_sessions[i] = None;
        return;
    }

    // Queue reply lines + prompt (window-1, packed to the session's max
    // packet size — KPC-3P style: join as many whole lines as fit, one
    // frame per ACK). run_engine_lines already appended the command-menu
    // prompt (at_command only), so this is just the transport.
    {
        let TcpClient { bbs, .. } = &mut *c;
        let BbsRuntime {
            server_sessions, ..
        } = bbs;
        let Some(s) = server_sessions.get_mut(i).and_then(|o| o.as_mut()) else {
            return;
        };
        for packed in pack_bbs_lines(&out_lines, s.max_packet_size) {
            s.pending_out.push_back(packed);
        }
    }
    // Kick the first chunk immediately if the window is free (the old
    // queue_bbs_output sent the first chunk right away).
    send_one_output_chunk(c, client_arc, loc, app_handle, my_callsign, my_ssid).await;
}

/// Split `text` into chunks of ≤ `limit` bytes without splitting a
/// UTF-8 char. Chunks of one logical line are reassembled by the peer's
/// rx buffer (standard terminal behavior: buffer until CR).
///
/// Moved here from bbs_link.rs in A6 so the kernel owns the one and only
/// chunking implementation (the old parallel link layer is deleted in B1).
pub(crate) fn chunk_text(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        if i - start + ch.len_utf8() > limit && i > start {
            out.push(text[start..i].to_string());
            start = i;
        }
    }
    out.push(text[start..].to_string());
    out
}

/// Pack engine reply lines into ≤ `limit`-octet frames (KPC-3P style:
/// join as many whole lines as fit, then flush — "send as much as we can").
/// The sender appends one trailing \r\n per frame, so the packer counts
/// 2 bytes per JOINED line and leaves the final terminator to the sender.
/// Lines longer than the limit are split by chunk_text (existing behavior).
///
/// Restored from the old bbs_link (pack_bbs_lines, deleted by B1) — the A6
/// merge moved chunk_text but dropped the line-joining half, which sent the
/// board's output one line per frame again.
pub(crate) fn pack_bbs_lines(elements: &[String], limit: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    for el in elements {
        started = true;
        if el.len() > limit {
            // Oversize single line — flush what we have, then split it.
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            out.extend(chunk_text(el, limit));
            continue;
        }
        // Would the frame (cur + \r\n + el + sender's trailing \r\n) fit?
        let extra = if cur.is_empty() {
            el.len()
        } else {
            2 + el.len()
        };
        if !cur.is_empty() && cur.len() + extra + 2 > limit {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push_str("\r\n");
        }
        cur.push_str(el);
    }
    if started {
        out.push(cur); // even an empty last line survives as its own frame
    }
    out
}
