// ── AX.25 state machine ─────────────────────────────────────────────
//
// Part of the `kernel::session` module (split for readability). Re-exported
// by the module root, so `crate::session::X` resolves exactly as before.

use super::*;

/// Represents a side effect to execute after the session loop.
/// Collecting effects instead of executing them inline avoids borrow
/// conflicts (we can't hold a mutable borrow on a session while also
/// accessing other parts of the client).
pub(crate) enum Effect {
    /// Send an immediate RR response (enquiry response, P-bit response).
    /// Always framed as RESPONSE (C-bit 0) per kernel enquiry_response/timeout_response.
    SendRR {
        remote: String,
        ssid: u8,
        digis: Vec<String>,
        nr: u8,
        pf_bit: bool,
    },
    /// Send REJ for out-of-sequence I-frame. F echoes the received P bit,
    /// per kernel `ax25_send_control(AX25_REJ, pf, AX25_RESPONSE)`.
    SendREJ {
        remote: String,
        ssid: u8,
        digis: Vec<String>,
        nr: u8,
        pf_bit: bool,
    },
    /// Send a raw deferred frame (UA, DM, SABM, etc.)
    SendFrame(Vec<u8>),
    /// Kernel requeue + kick: retransmit the session's pending I-frame.
    SendPending(SessionLoc),
    /// Spawn T3 keep-alive monitoring for a session
    SpawnKeepalive(SessionLoc, tokio::task::JoinHandle<()>),
    /// Abort an existing keep-alive task for a session
    AbortKeepalive(SessionLoc),
    /// Store a SABM retry handle (kernel establish_data_link link resets)
    SpawnSabmRetry(SessionLoc, tokio::task::JoinHandle<()>),
    /// Abort + replace the T1 recovery timer (kernel T1 restart after requeue)
    RestartRecovery(SessionLoc, tokio::task::JoinHandle<()>),
    /// Emit a UI event from inside a session handler (no client access needed).
    Emit(&'static str, serde_json::Value),
    /// Feed a received I-frame's text into the session's BBS engine
    /// (server sessions only). Executed with full TcpClient access so the
    /// engine can use the BBS store/config; reply lines are queued into
    /// `pending_out` and the first chunk is kicked out immediately.
    EngineFeed(SessionLoc, String),
    /// Release a listener's server-pool slot after a peer-initiated teardown
    /// (DISC/DM) or a refused connect. Without this the slot stays occupied
    /// with a Disconnected session, so the PBBS badge keeps counting a user
    /// who has gone away and the pool drains to "board full".
    FreeServerSlot(SessionLoc),
    /// Send the next queued output chunk when the window is free (window-1).
    /// Pushed after an ACK frees the window and after an engine feed queues
    /// reply lines; the shared drain implementation lives in
    /// `send_one_output_chunk`.
    DrainOutput(SessionLoc),
}

/// Collects operations deferred during the session loop so they can be
/// executed after the loop, avoiding borrow conflicts.
pub(crate) struct DeferredOps(Vec<Effect>);

impl DeferredOps {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn push(&mut self, effect: Effect) {
        self.0.push(effect);
    }

    /// Queue an RR response for the given session (enquiry/poll response).
    pub(crate) fn send_rr(&mut self, session: &Ax25Session, pf_bit: bool) {
        self.0.push(Effect::SendRR {
            remote: session.remote.clone(),
            ssid: session.remote_ssid,
            digis: session.digis.clone(),
            nr: session.nr,
            pf_bit,
        });
    }

    /// Queue a REJ response for the given session (out-of-sequence I-frame).
    fn send_rej(&mut self, session: &Ax25Session, pf_bit: bool) {
        self.0.push(Effect::SendREJ {
            remote: session.remote.clone(),
            ssid: session.remote_ssid,
            digis: session.digis.clone(),
            nr: session.nr,
            pf_bit,
        });
    }

    /// Consume the effects vector — for extraction into a pure transition function.
    pub(crate) fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.0)
    }

    /// Execute all collected effects against the TcpClient.
    async fn execute(
        &mut self,
        c: &mut TcpClient,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        for effect in self.take_effects() {
            match effect {
                Effect::SendRR {
                    remote,
                    ssid,
                    digis,
                    nr,
                    pf_bit,
                } => {
                    let rr_control = if pf_bit {
                        0x11 | (nr << 5)
                    } else {
                        0x01 | (nr << 5)
                    };
                    // RESPONSE frame (C-bit 0) — kernel enquiry_response/timeout_response.
                    // (v0.9.0-kernel-test: was `true`/COMMAND — inverted vs kernel + Android.)
                    let mut rr_frame = ax25::encode_ax25_header(
                        &remote,
                        ssid,
                        my_callsign,
                        my_ssid,
                        false,
                        &digis,
                    );
                    rr_frame.push(rr_control);
                    // Emit via the raw-frame parser so the digipeater path and
                    // F-bit show correctly (consistent with other sent frames).
                    emit_tx_frame(app_handle.as_ref(), &rr_frame);
                    send_frame_logged(c, &rr_frame).await;
                }
                Effect::SendREJ {
                    remote,
                    ssid,
                    digis,
                    nr,
                    pf_bit,
                } => {
                    // Kernel sends REJ as RESPONSE with F echoing the received P bit.
                    let rej_control = 0x09 | (nr << 5) | (if pf_bit { 0x10 } else { 0x00 });
                    let mut rej_frame = ax25::encode_ax25_header(
                        &remote,
                        ssid,
                        my_callsign,
                        my_ssid,
                        false,
                        &digis,
                    );
                    rej_frame.push(rej_control);
                    // Emit via the raw-frame parser so sent REJs show the via path.
                    emit_tx_frame(app_handle.as_ref(), &rej_frame);
                    send_frame_logged(c, &rej_frame).await;
                }
                Effect::SendFrame(frame) => {
                    // Every transmitted frame is visible in the unproto panel
                    emit_tx_frame(app_handle.as_ref(), &frame);
                    send_frame_logged(c, &frame).await;
                }
                Effect::SendPending(loc) => {
                    // Kernel requeue_frames + ax25_kick: retransmit the pending I-frame.
                    retransmit_pending(c, app_handle, loc, my_callsign, my_ssid).await;
                }
                Effect::SpawnKeepalive(loc, handle) => {
                    match loc {
                        // C-tabs: the handle lives in the tab-indexed vector.
                        SessionLoc::Tab(tab) => {
                            if tab < c.ka_handles.len() {
                                c.ka_handles[tab] = Some(handle);
                            }
                        }
                        // Server sessions: the handle lives on the session.
                        SessionLoc::Server(i) => {
                            if let Some(s) =
                                c.bbs.server_sessions.get_mut(i).and_then(|o| o.as_mut())
                            {
                                s.keepalive_handle = Some(handle);
                            }
                        }
                    }
                }
                Effect::AbortKeepalive(loc) => match loc {
                    SessionLoc::Tab(tab) => {
                        if let Some(h) = c.ka_handles.get_mut(tab).and_then(|o| o.take()) {
                            h.abort();
                        }
                    }
                    SessionLoc::Server(i) => {
                        if let Some(h) = c
                            .bbs
                            .server_sessions
                            .get_mut(i)
                            .and_then(|o| o.as_mut())
                            .and_then(|s| s.keepalive_handle.take())
                        {
                            h.abort();
                        }
                    }
                },
                Effect::SpawnSabmRetry(loc, handle) => {
                    if let Some(s) = c.session_mut(loc) {
                        s.sabm_handle = Some(handle);
                    }
                }
                Effect::RestartRecovery(loc, handle) => {
                    if let Some(s) = c.session_mut(loc) {
                        if let Some(h) = s.retry_handle.take() {
                            h.abort();
                        }
                        s.retry_handle = Some(handle);
                    }
                }
                Effect::EngineFeed(loc, text) => {
                    feed_server_engine(c, client_arc, loc, &text, app_handle, my_callsign, my_ssid)
                        .await;
                }
                Effect::DrainOutput(loc) => {
                    send_one_output_chunk(c, client_arc, loc, app_handle, my_callsign, my_ssid)
                        .await;
                }
                Effect::FreeServerSlot(loc) => {
                    if let SessionLoc::Server(i) = loc {
                        if let Some(slot) = c.bbs.server_sessions.get_mut(i) {
                            if let Some(s) = slot.as_mut() {
                                for h in [
                                    s.keepalive_handle.take(),
                                    s.retry_handle.take(),
                                    s.sabm_handle.take(),
                                ]
                                .into_iter()
                                .flatten()
                                {
                                    h.abort();
                                }
                            }
                            *slot = None;
                        }
                    }
                }
                Effect::Emit(event, payload) => {
                    app_handle.emit(event, payload);
                }
            }
        }
    }
}

/// Kernel requeue_frames + ax25_kick: retransmit the session's pending
/// I-frame with the current N(R), and show it in the Unproto monitor.
async fn retransmit_pending(
    c: &mut TcpClient,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    loc: SessionLoc,
    my_callsign: &str,
    my_ssid: u8,
) {
    let (remote, remote_ssid, digis, nr, pending_ns, pending_text) = {
        let Some(s) = c.session_ref(loc) else {
            return;
        };
        let Some(pending_ns) = s.pending_ns else {
            return;
        };
        if s.pending_text.is_empty() {
            return;
        }
        (
            s.remote.clone(),
            s.remote_ssid,
            s.digis.clone(),
            s.nr,
            pending_ns,
            s.pending_text.clone(),
        )
    };
    let info_bytes = ax25::normalize_linpac_text(&pending_text);
    let frame = ax25::build_iframe(
        &remote,
        remote_ssid,
        my_callsign,
        my_ssid,
        pending_ns,
        nr,
        &info_bytes,
        &digis,
    );
    send_frame_logged(c, &frame).await;
    // Emit retransmitted I-frame to the Unproto monitor
    let src_label = ax25::fmt_call(my_callsign, my_ssid);
    let dest_label = ax25::fmt_call(&remote, remote_ssid);
    let via_part = ax25::format_via(&digis);
    let radio_header = format!(
        "radio: fm {} to {} {}ctl I N(S)={} N(R)={} pid=F0(Text) len {}",
        src_label,
        dest_label,
        via_part,
        pending_ns,
        nr,
        info_bytes.len()
    );
    let raw_kiss = ax25::fmt_raw_kiss(&frame);
    let formatted = format!("{}>{}: {}", src_label, dest_label, pending_text);
    emit_unproto_frame(
        app_handle.as_ref(),
        &src_label,
        &dest_label,
        &pending_text,
        &formatted,
        "I",
        &digis,
        &radio_header,
        &raw_kiss,
        true,
    );
}

// ── Per-state frame handlers ──────────────────────────────
//
// Each handler covers one AX.25 link state (kernel states 0-4). Shared
// building blocks (UA send, N(R)-error recovery, I-frame acceptance,
// disconnect) live in helper methods below so Connected and TimerRecovery —
// which process I-frames identically — share one implementation.

/// Decoded per-frame facts passed to every state handler.
pub(crate) struct FrameCtx<'a> {
    pub(crate) src: &'a str,
    pub(crate) src_ssid: u8,
    pub(crate) dest: &'a str,
    pub(crate) dest_ssid: u8,
    pub(crate) control: u8,
    pub(crate) info: &'a [u8],
    pub(crate) frame_type: &'a str,
    pub(crate) digis: &'a [(String, u8, bool)],
    pub(crate) pf: bool,
    pub(crate) is_command: bool,
    pub(crate) is_iframe: bool,
    pub(crate) is_sframe: bool,
    pub(crate) is_uframe: bool,
    pub(crate) nr_field: u8,
}

impl Ax25Session {
    /// Queue a UA frame to the peer (SABM re-establish / DISC confirm).
    fn send_ua(&mut self, deferred: &mut DeferredOps, my_callsign: &str, my_ssid: u8) {
        let ua = ax25::build_ax25_frame(
            &self.remote,
            self.remote_ssid,
            my_callsign,
            my_ssid,
            ax25::UA,
            0xF0,
            &[],
            &self.digis,
            false,
        );
        deferred.push(Effect::SendFrame(ua));
    }

    /// Whether an inbound frame belongs to this connected C-tab session.
    ///
    /// Beyond the source/dest match (enforced by the per-state handlers), a
    /// connection established THROUGH a digipeater must arrive via the
    /// session's configured first hop — the digipeater closest to us (e.g.
    /// the "KBANN" in "KK6SEN -> COOL via KBANN"). That way a copy of the far
    /// station's frame heard DIRECTLY (no via) or via a different path never
    /// drives this tab; only the copy carried by the digipeater we dialed
    /// through is shown. A direct connection has no digis configured, so the
    /// path is not enforced (behavior unchanged).
    pub(crate) fn path_accepts(&self, ctx: &FrameCtx) -> bool {
        // The per-handler guards own src/dest matching and teardown handling;
        // only enforce the via path for frames sourced from this peer.
        if ctx.src != self.remote || ctx.src_ssid != self.remote_ssid {
            return true;
        }
        if self.digis.is_empty() {
            return true; // direct connection — nothing to enforce
        }
        // Connection-establishment responses (UA) must not be dropped on a
        // noisy multi-hop link. The first UA back can be caught before our
        // closest digi has re-keyed it (its H-bit clear); dropping that copy
        // throws away the exact frame that completes the connect, so the app
        // stays in AwaitingConnect and the T1 retry re-sends SABM — making the
        // peer re-welcome and thrash the link. A UA completes the link, so the
        // H-bit filter is counterproductive for it.
        if ctx.is_uframe && crate::ax25::is_ua_ctl(ctx.control) {
            return true;
        }
        // Frame from our peer must arrive through the first hop we configured
        // (the digipeater closest to us) AND be the copy that hop repeated
        // back to us (its H-bit set). With multiple hops the peer transmits
        // toward us through the REVERSE path, so our closest hop (digis[0])
        // appears at the END of the inbound digi list, not the start — match
        // it anywhere in the path. The pre-repeat legs (H-bit clear on our
        // closest hop) must NOT drive the tab — only the copy digipeated to
        // us does.
        let want = self.digis[0].split('-').next().unwrap_or("");
        ctx.digis
            .iter()
            .any(|(call, _, h_bit)| *h_bit && call.eq_ignore_ascii_case(want))
    }

    /// Invalid N(R) → kernel nr_error_recovery: send SABM(P=1), start the
    /// connect retry task, and drop to state 1.
    fn nr_error_recovery(
        &mut self,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        let sabm = ax25::build_sabm(
            &self.remote,
            self.remote_ssid,
            my_callsign,
            my_ssid,
            &self.digis,
        );
        deferred.push(Effect::SendFrame(sabm));
        let handle = crate::commands::spawn_connect_retry(
            crate::commands::RetryTarget::Sabm,
            client_arc.clone(),
            self.loc,
            app_handle.clone(),
        );
        deferred.push(Effect::SpawnSabmRetry(self.loc, handle));
        self.reset();
        self.state = Ax25ConnState::AwaitingConnect;
    }

    /// Mark the link dead: state 0, abort the keepalive task, notify the UI.
    pub(crate) fn disconnect_link(
        &mut self,
        reason: &str,
        deferred: &mut DeferredOps,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    ) {
        self.state = Ax25ConnState::Disconnected;
        self.pending_ns = None;
        deferred.push(Effect::AbortKeepalive(self.loc));
        // A board user who sent DISC (or DM) is gone: return the pool slot
        // now. C-tabs are permanent and must never be freed.
        if self.role == SessionRole::Server {
            deferred.push(Effect::FreeServerSlot(self.loc));
        }
        if !self.invisible {
            app_handle.emit(
                "session-disconnected",
                serde_json::json!({
                    "tab": self.tab,
                    "reason": reason,
                }),
            );
        }
    }

    /// Re-send the pending frame and restart the recovery timer (kernel
    /// requeue on an unacked poll response).
    fn requeue_pending(
        &mut self,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    ) {
        deferred.push(Effect::SendPending(self.loc));
        let handle = spawn_recovery_timer(client_arc.clone(), self.loc, app_handle);
        deferred.push(Effect::RestartRecovery(self.loc, handle));
    }

    /// Go-Back-N: reset N(S) to the peer's N(R) and retransmit from there.
    fn retransmit_from(
        &mut self,
        nr_field: u8,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    ) {
        self.ns = nr_field;
        self.pending_ns = Some(nr_field);
        self.requeue_pending(deferred, client_arc, app_handle);
    }

    /// ACK pending frames when N(R) is valid; otherwise run N(R)-error recovery.
    /// A valid response with NOTHING outstanding (kernel ax25_frames_acked:
    /// V(A)==V(S)) also ends Timer Recovery — the peer is alive and in sync,
    /// there is no reason to keep polling it to N2.
    fn ack_or_recover(
        &mut self,
        nr_field: u8,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        if nr_valid(self, nr_field) {
            if nr_acks_pending(self, nr_field) || self.pending_ns.is_none() {
                self.ack_pending(nr_field, deferred, app_handle);
                if self.state == Ax25ConnState::TimerRecovery {
                    self.n2count = 0;
                    self.state = Ax25ConnState::Connected;
                    self.last_rx_time = Some(std::time::Instant::now());
                    let handle = spawn_keepalive(client_arc.clone(), self.loc, app_handle);
                    deferred.push(Effect::SpawnKeepalive(self.loc, handle));
                }
            }
        } else {
            self.nr_error_recovery(deferred, client_arc, app_handle, my_callsign, my_ssid);
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Received REJ: Go-Back-N retransmit from N(R) (kernel state3/4).
    /// When `exit_recovery` is set (poll response in Timer Recovery) the
    /// kernel also clears the retry counter and — if the REJ acks
    /// everything — drops back to Connected and restarts the keepalive.
    fn on_rej(
        &mut self,
        ctx: &FrameCtx,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
        exit_recovery: bool,
    ) {
        self.remote_busy = false;
        if exit_recovery {
            self.n2count = 0;
        }
        if ctx.is_command && ctx.pf {
            self.rr_pending = false; // kernel enquiry_response clears ACK_PENDING
            deferred.send_rr(self, true);
        }
        if nr_valid(self, ctx.nr_field) {
            if ctx.nr_field == self.ns {
                // All our frames acked — nothing to retransmit
                if self.pending_ns.is_some() {
                    self.ack_pending(ctx.nr_field, deferred, app_handle);
                }
                if exit_recovery {
                    // Poll response acked everything — back to Connected,
                    // restart T3 keepalive.
                    self.state = Ax25ConnState::Connected;
                    self.last_rx_time = Some(std::time::Instant::now());
                    let handle = spawn_keepalive(client_arc.clone(), self.loc, app_handle);
                    deferred.push(Effect::SpawnKeepalive(self.loc, handle));
                }
            } else {
                // Reset N(S) to requested value and retransmit pending
                self.retransmit_from(ctx.nr_field, deferred, client_arc, app_handle);
            }
        } else {
            self.nr_error_recovery(deferred, client_arc, app_handle, my_callsign, my_ssid);
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// I-frame from the peer — identical processing in Connected (state 3)
    /// and TimerRecovery (state 4): validate N(R), ack outstanding frames,
    /// then accept in-sequence data (T2-delayed or P-bit RR) or latch REJ.
    fn on_iframe(
        &mut self,
        received_ns: u8,
        nr_field: u8,
        pf: bool,
        info: &[u8],
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        if !nr_valid(self, nr_field) {
            self.nr_error_recovery(deferred, client_arc, app_handle, my_callsign, my_ssid);
            return;
        }
        if nr_acks_pending(self, nr_field) {
            self.ack_pending(nr_field, deferred, app_handle);
        }
        if received_ns == self.nr {
            // In-sequence — accept
            self.nr = (self.nr + 1) & 0x07;
            self.reject_set = false;
            let txt = ax25::info_to_string(info);
            let txt = txt.replace("\r\n", "\n").replace('\r', "\n");
            if !txt.is_empty() {
                if self.is_chat() && is_bell_command(&txt) {
                    // Remote rang the bell — the UI plays the bell sound and
                    // writes a "*** BELL ***" line into that tab. The text
                    // itself still displays, so the transcript stays honest.
                    deferred.push(Effect::Emit(
                        "chat-bell",
                        serde_json::json!({ "tab": self.tab }),
                    ));
                }
                if self.bbs.is_some() {
                    // Server session: feed the engine (line-buffered,
                    // replies queued into pending_out). The engine feed
                    // runs in execute() with full client access (store,
                    // config, and the send path).
                    deferred.push(Effect::EngineFeed(self.loc, txt.clone()));
                } else if !self.invisible {
                    app_handle.emit(
                        "session-iframe",
                        serde_json::json!({
                            "tab": self.tab,
                            "text": txt,
                            "ns": received_ns,
                        }),
                    );
                }
            }
            if pf {
                // Kernel: enquiry_response (RR F=1) immediately
                self.rr_pending = false; // kernel enquiry_response clears ACK_PENDING
                if let Some(h) = self.t2_handle.take() {
                    h.abort();
                }
                deferred.send_rr(self, true);
            } else {
                // T2-delayed RR — reload the deadline on EVERY received
                // in-sequence I-frame. A node that sends several packets
                // back-to-back before expecting an ACK (the case Josh hit)
                // must get ONE ack once it goes quiet (or polls with P=1) —
                // not an ack mid-burst. We abort any pending T2 and re-arm
                // it so the deadline slides forward as long as data keeps
                // arriving; the last timer to survive fires after a full
                // T2 of silence. Matches the Linux ax25 t2timer behavior
                // (ack only when idle or polled).
                self.arm_t2_ack(); // pure policy: rr_target_nr / rr_pending
                if let Some(h) = self.t2_handle.take() {
                    h.abort();
                }
                self.t2_handle = Some(spawn_t2_timer(client_arc.clone(), self.loc));
            }
        } else {
            // Out-of-sequence: kernel AX25_COND_REJECT latch.
            // REJ is sent ONCE per gap; further OOS frames get
            // no response (unless polled). No duplicate detection.
            if self.reject_set {
                if pf {
                    self.rr_pending = false; // kernel enquiry_response clears ACK_PENDING
                    deferred.send_rr(self, true);
                }
            } else {
                self.reject_set = true;
                deferred.send_rej(self, pf); // kernel echoes received P into F
                                             // Kernel clears ACK_PENDING when REJ is sent
                self.rr_pending = false;
            }
        }
    }

    /// Kernel STATE_1 — SABM sent, awaiting UA.
    fn handle_awaiting_connect(
        &mut self,
        ctx: &FrameCtx,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        if ctx.src != self.remote
            || ctx.src_ssid != self.remote_ssid
            || ctx.dest != my_callsign
            || ctx.dest_ssid != my_ssid
        {
            return;
        }
        if ctx.is_uframe && ax25::is_sabm_ctl(ctx.control) {
            // SABM collision: both sides sent SABM. Kernel state 1 replies
            // UA (F echoes P) and STAYS in state 1 — the SABM retry keeps
            // running until the peer's UA arrives (ax25_std_state1_machine).
            self.send_ua(deferred, my_callsign, my_ssid);
        } else if ctx.is_uframe && ax25::is_disc_ctl(ctx.control) {
            // DISC → DM(F = echo of P) (kernel state1)
            let dm_control = if ctx.pf { 0x1F } else { 0x0F };
            let dm = ax25::build_ax25_frame(
                &self.remote,
                self.remote_ssid,
                my_callsign,
                my_ssid,
                dm_control,
                0xF0,
                &[],
                &self.digis,
                false,
            );
            deferred.push(Effect::SendFrame(dm));
        } else if ctx.is_uframe && ax25::is_ua_ctl(ctx.control) && ctx.pf {
            // UA with F=1 → Connected (kernel requires the final bit)
            self.state = Ax25ConnState::Connected;
            self.reset();
            self.last_rx_time = Some(std::time::Instant::now());
            let handle = spawn_keepalive(client_arc.clone(), self.loc, app_handle);
            deferred.push(Effect::SpawnKeepalive(self.loc, handle));
            if !self.invisible {
                app_handle.emit(
                    "session-connected",
                    serde_json::json!({
                        "tab": self.tab,
                        "remote": self.remote,
                        "remote_ssid": self.remote_ssid,
                    }),
                );
            }
        } else if ctx.is_uframe && ax25::is_dm_ctl(ctx.control) && ctx.pf {
            // DM with F=1 → connection refused (kernel: ECONNREFUSED)
            self.disconnect_link("Connection rejected (DM)", deferred, app_handle);
        }
        // Kernel ignores I/S frames in state 1 (no implicit connect).
    }

    /// Kernel STATE_3 — connected.
    fn handle_connected(
        &mut self,
        ctx: &FrameCtx,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        if ctx.src != self.remote || ctx.src_ssid != self.remote_ssid {
            // Echoed/reversed DM — remote has disconnected our session
            if ctx.dest == self.remote
                && ctx.src == my_callsign
                && (ctx.frame_type == "DM+" || ctx.frame_type == "DM-")
            {
                self.disconnect_link("Remote disconnected (DM)", deferred, app_handle);
            }
            return;
        }

        // Track last receive time for T3 keep-alive
        self.last_rx_time = Some(std::time::Instant::now());

        // Only process frames addressed to us (exact callsign+SSID)
        if ctx.dest != my_callsign || ctx.dest_ssid != my_ssid {
            return;
        }

        if ctx.is_uframe {
            match ctx.control & 0xEF {
                ax25::SABM_CTL => {
                    // SABM from remote → UA + reset, stay connected (link re-establish)
                    self.send_ua(deferred, my_callsign, my_ssid);
                    self.reset();
                    self.last_rx_time = Some(std::time::Instant::now());
                    if !self.invisible {
                        app_handle.emit(
                            "session-connected",
                            serde_json::json!({
                                "tab": self.tab,
                                "remote": self.remote,
                                "remote_ssid": self.remote_ssid,
                            }),
                        );
                    }
                }
                ax25::DISC_CTL => {
                    // DISC → UA immediately, then disconnect (kernel)
                    self.send_ua(deferred, my_callsign, my_ssid);
                    self.disconnect_link("Remote disconnected", deferred, app_handle);
                }
                ax25::DM_CTL => {
                    // DM → disconnect, NO UA (kernel state3)
                    self.disconnect_link("Remote disconnected (DM)", deferred, app_handle);
                }
                0x87 => {
                    // FRMR → kernel establish_data_link: SABM(P=1), state 1
                    self.nr_error_recovery(deferred, client_arc, app_handle, my_callsign, my_ssid);
                    self.last_rx_time = Some(std::time::Instant::now());
                }
                _ => {
                    // UA, SABME, XID, TEST — kernel ignores these in state 3
                }
            }
            return;
        }
        if ctx.is_sframe {
            let s_type = ctx.control & 0x0F;
            if s_type == 0x01 || s_type == 0x05 {
                // RR / RNR: PEER_RX_BUSY flag, poll response, N(R) validation
                self.remote_busy = s_type == 0x05;
                if ctx.is_command && ctx.pf {
                    // enquiry_response: RR(F=1) as RESPONSE
                    self.rr_pending = false; // kernel enquiry_response clears ACK_PENDING
                    deferred.send_rr(self, true);
                }
                self.ack_or_recover(
                    ctx.nr_field,
                    deferred,
                    client_arc,
                    app_handle,
                    my_callsign,
                    my_ssid,
                );
            } else if s_type == 0x09 {
                // REJ: Go-Back-N retransmit from N(R) (kernel state3)
                self.on_rej(
                    ctx,
                    deferred,
                    client_arc,
                    app_handle,
                    my_callsign,
                    my_ssid,
                    false,
                );
            }
            return;
        }
        if ctx.is_iframe {
            let received_ns = (ctx.control >> 1) & 0x07;
            self.on_iframe(
                received_ns,
                ctx.nr_field,
                ctx.pf,
                ctx.info,
                deferred,
                client_arc,
                app_handle,
                my_callsign,
                my_ssid,
            );
        }
    }

    /// Kernel STATE_4 — Timer Recovery.
    fn handle_timer_recovery(
        &mut self,
        ctx: &FrameCtx,
        deferred: &mut DeferredOps,
        client_arc: &Arc<Mutex<TcpClient>>,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        if ctx.src != self.remote
            || ctx.src_ssid != self.remote_ssid
            || ctx.dest != my_callsign
            || ctx.dest_ssid != my_ssid
        {
            return;
        }
        self.last_rx_time = Some(std::time::Instant::now());
        if ctx.is_uframe {
            match ctx.control & 0xEF {
                ax25::SABM_CTL => {
                    // SABM → UA, reset, back to Connected (kernel state4)
                    self.send_ua(deferred, my_callsign, my_ssid);
                    self.reset();
                    self.state = Ax25ConnState::Connected;
                    self.last_rx_time = Some(std::time::Instant::now());
                    let handle = spawn_keepalive(client_arc.clone(), self.loc, app_handle);
                    deferred.push(Effect::SpawnKeepalive(self.loc, handle));
                    if !self.invisible {
                        app_handle.emit(
                            "session-connected",
                            serde_json::json!({
                                "tab": self.tab,
                                "remote": self.remote,
                                "remote_ssid": self.remote_ssid,
                            }),
                        );
                    }
                }
                ax25::DISC_CTL => {
                    // DISC → UA + disconnect
                    self.send_ua(deferred, my_callsign, my_ssid);
                    self.disconnect_link("Remote disconnected", deferred, app_handle);
                }
                ax25::DM_CTL => {
                    // DM → disconnect (no UA)
                    self.disconnect_link("Remote disconnected (DM)", deferred, app_handle);
                }
                _ => {}
            }
            return;
        }
        if ctx.is_sframe {
            let s_type = ctx.control & 0x0F;
            if s_type == 0x01 || s_type == 0x05 {
                // RR / RNR in recovery
                self.remote_busy = s_type == 0x05;
                if !ctx.is_command && ctx.pf {
                    // Poll response (F=1 RESPONSE) — kernel exits recovery here.
                    // Kernel ax25_std_timeout_response semantics: the retry
                    // budget (n2count) resets ONLY when the response actually
                    // ACKs the pending frame(s). A response that leaves frames
                    // unacked must NOT reset it, or a peer that answers every
                    // poll (without acking) keeps the RR loop alive forever —
                    // n2count stays pinned at 1 and never climbs to N2 (the
                    // AC0ZH-1 trace). The recovery timer keeps incrementing it
                    // until N2, then sends DM and disconnects.
                    if nr_valid(self, ctx.nr_field) {
                        if nr_acks_pending(self, ctx.nr_field) || self.pending_ns.is_none() {
                            // All frames acked — or nothing was outstanding
                            // (kernel ax25_frames_acked: V(A)==V(S)) → budget
                            // reset, back to state 3. The rule above still
                            // holds: an answer that leaves frames unacked
                            // keeps its retry budget and climbs to N2.
                            self.n2count = 0;
                            self.ack_pending(ctx.nr_field, deferred, app_handle);
                            self.state = Ax25ConnState::Connected;
                            self.last_rx_time = Some(std::time::Instant::now());
                            let handle = spawn_keepalive(client_arc.clone(), self.loc, app_handle);
                            deferred.push(Effect::SpawnKeepalive(self.loc, handle));
                        } else {
                            // Frames still unacked → requeue + retransmit (kernel)
                            self.requeue_pending(deferred, client_arc, app_handle);
                        }
                    } else {
                        self.nr_error_recovery(
                            deferred,
                            client_arc,
                            app_handle,
                            my_callsign,
                            my_ssid,
                        );
                    }
                } else {
                    // Command poll or non-final — respond + validate N(R)
                    if ctx.is_command && ctx.pf {
                        self.rr_pending = false; // kernel enquiry_response clears ACK_PENDING
                        deferred.send_rr(self, true);
                    }
                    self.ack_or_recover(
                        ctx.nr_field,
                        deferred,
                        client_arc,
                        app_handle,
                        my_callsign,
                        my_ssid,
                    );
                }
            } else if s_type == 0x09 {
                // REJ in recovery — poll response exits recovery (kernel state4)
                self.on_rej(
                    ctx,
                    deferred,
                    client_arc,
                    app_handle,
                    my_callsign,
                    my_ssid,
                    !ctx.is_command && ctx.pf,
                );
            }
            return;
        }
        if ctx.is_iframe {
            // I-frame in recovery — same processing as state 3, no state exit
            let received_ns = (ctx.control >> 1) & 0x07;
            self.on_iframe(
                received_ns,
                ctx.nr_field,
                ctx.pf,
                ctx.info,
                deferred,
                client_arc,
                app_handle,
                my_callsign,
                my_ssid,
            );
        }
    }

    /// Kernel STATE_2 — DISC sent, awaiting UA/DM.
    fn handle_awaiting_disconnect(
        &mut self,
        ctx: &FrameCtx,
        deferred: &mut DeferredOps,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        my_callsign: &str,
        my_ssid: u8,
    ) {
        if ctx.src != self.remote
            || ctx.src_ssid != self.remote_ssid
            || ctx.dest != my_callsign
            || ctx.dest_ssid != my_ssid
        {
            return;
        }
        if ctx.is_uframe && (ax25::is_ua_ctl(ctx.control) || ax25::is_dm_ctl(ctx.control)) {
            // UA or DM → disconnect confirmed
            self.state = Ax25ConnState::Disconnected;
            self.remote.clear();
            self.reset();
            deferred.push(Effect::AbortKeepalive(self.loc));
            if !self.invisible {
                app_handle.emit(
                    "session-disconnected",
                    serde_json::json!({
                        "tab": self.tab,
                        "reason": "Disconnected",
                    }),
                );
            }
        } else if (ctx.is_iframe || ctx.is_sframe) && ctx.pf {
            // Kernel state2: polled I/S frames get DM(P=1) RESPONSE
            let dm = ax25::build_ax25_frame(
                &self.remote,
                self.remote_ssid,
                my_callsign,
                my_ssid,
                0x1F,
                0xF0,
                &[],
                &self.digis,
                false,
            );
            deferred.push(Effect::SendFrame(dm));
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Kernel STATE_0 — disconnected (ax25_std_state0_machine): only SABM/SABME
    /// and DISC get a DM response (we have no listener). Unsolicited I/S
    /// frames are IGNORED — they belong to another session/tab or a
    /// different KISS client sharing this TNC, and answering DM is
    /// read by the remote as a disconnect request that kills a live
    /// session. Respond only for THIS session's remote (idle tabs
    /// keep remote=""), only when the frame is addressed exactly to
    /// us, never when another live session owns this source, and at
    /// most once per frame.
    pub(crate) fn handle_disconnected(
        &mut self,
        ctx: &FrameCtx,
        deferred: &mut DeferredOps,
        my_callsign: &str,
        my_ssid: u8,
        active_remotes: &[(String, u8)],
        dm_sent: &mut bool,
        bbs_ctx: Option<(&mut crate::bbs::BbsStore, &crate::bbs::BbsConfig)>,
    ) {
        let is_ui = ax25::is_ui_ctl(ctx.control);
        let is_sabm = ax25::is_sabm_ctl(ctx.control);
        let is_disc = ax25::is_disc_ctl(ctx.control);

        // Server role (message board listener): SABM in state 0 accepts the
        // link (kernel state0 → state3) — UA, Connected, heard record, and
        // the banner + prompt queued for the output drain (A6). Client role
        // never takes this branch. `bbs_ctx` is only meaningful here; the
        // C-tab dispatch always passes None.
        if self.role == SessionRole::Server
            && is_sabm
            && ctx.src == self.remote
            && ctx.src_ssid == self.remote_ssid
            && ctx.dest == my_callsign
            && ctx.dest_ssid == my_ssid
        {
            if self.is_chat() {
                // Direct-chat listener: accept the link. No banner, no prompt,
                // no store — the tab's "Connected" line is emitted by the
                // router once the state machine returns.
                self.send_ua(deferred, my_callsign, my_ssid);
                self.state = Ax25ConnState::Connected;
                self.last_rx_time = Some(Instant::now());
                return;
            }
            let Some((store, cfg)) = bbs_ctx else {
                return;
            };
            self.send_ua(deferred, my_callsign, my_ssid);
            self.state = Ax25ConnState::Connected;
            self.last_rx_time = Some(Instant::now());
            store.record_heard(ctx.src);
            let Some(engine) = self.bbs.as_mut() else {
                return;
            };
            let mut lines = engine.connect_output(store, cfg);
            lines.push(engine.prompt(cfg));
            for packed in pack_bbs_lines(&lines, self.max_packet_size) {
                self.pending_out.push_back(packed);
            }
            // Kick the first banner chunk immediately (window is free — UA
            // was a U-frame, no I-frame outstanding). The old bbs_link
            // queue_bbs_output sent the first chunk right away.
            deferred.push(Effect::DrainOutput(self.loc));
            return;
        }

        if !*dm_sent
            && ctx.src == self.remote
            && ctx.src_ssid == self.remote_ssid
            && !is_ui
            && (is_sabm || is_disc)
            && ctx.dest == my_callsign
            && ctx.dest_ssid == my_ssid
            && !active_remotes.contains(&(ctx.src.to_string(), ctx.src_ssid))
        {
            *dm_sent = true;
            let dm_control = if ctx.pf { 0x1F } else { 0x0F };
            let dm_frame = ax25::build_ax25_frame(
                ctx.src,
                ctx.src_ssid,
                my_callsign,
                my_ssid,
                dm_control,
                0xF0,
                &[],
                &[],
                false,
            );
            deferred.push(Effect::SendFrame(dm_frame));
        }
    }
}

/// Dispatch a single frame to a session based on its current AX.25 state.
///
/// Shared by the two paths in `run_state_machine` — the server-pool
/// single-session branch and the C-tab multi-session loop — so the per-state
/// handler calls can never drift between copies. The caller supplies the
/// callsign/ssid identity to gate on (board for server sessions, station for
/// C-tabs) plus the `active_remotes`/`dm_sent` DM-suppression state, because
/// the two paths build them differently (server uses fresh empties, C-tabs
/// use the shared pool-wide values).
#[allow(clippy::too_many_arguments)]
fn dispatch_state(
    session: &mut Ax25Session,
    ctx: &FrameCtx,
    deferred: &mut DeferredOps,
    client_arc: &Arc<Mutex<TcpClient>>,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    callsign: &str,
    ssid: u8,
    active_remotes: &[(String, u8)],
    dm_sent: &mut bool,
    bbs_ctx: Option<(&mut crate::bbs::BbsStore, &crate::bbs::BbsConfig)>,
) {
    match session.state {
        Ax25ConnState::AwaitingConnect => {
            session.handle_awaiting_connect(ctx, deferred, client_arc, app_handle, callsign, ssid);
        }
        Ax25ConnState::Connected => {
            session.handle_connected(ctx, deferred, client_arc, app_handle, callsign, ssid);
        }
        Ax25ConnState::TimerRecovery => {
            session.handle_timer_recovery(ctx, deferred, client_arc, app_handle, callsign, ssid);
        }
        Ax25ConnState::AwaitingDisconnect => {
            session.handle_awaiting_disconnect(ctx, deferred, app_handle, callsign, ssid);
        }
        Ax25ConnState::Disconnected => {
            session.handle_disconnected(
                ctx,
                deferred,
                callsign,
                ssid,
                active_remotes,
                dm_sent,
                bbs_ctx,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Run the AX.25 connected-mode state machine against all sessions.
///
/// Decodes the incoming frame once, then dispatches to the per-state
/// handler for each session. Deferred operations are collected during
/// the dispatch and executed afterwards to avoid borrow conflicts.
pub(crate) async fn run_state_machine(
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    client_arc: &Arc<Mutex<TcpClient>>,
    dest: &str,
    dest_ssid: u8,
    src: &str,
    src_ssid: u8,
    control: u8,
    info: &[u8],
    frame_type: &str,
    digis: &[(String, u8, bool)],
    src_c_bit: bool,
    target: Option<SessionLoc>,
) {
    let mut c = client_arc.lock().await;
    let my_callsign = c.callsign.clone();
    let my_ssid = c.ssid;

    // Deferred operations — collected during the session loop and executed after
    // to avoid borrow conflicts (we can't hold a mutable borrow on session
    // while also accessing other parts of the client).
    let mut deferred = DeferredOps::new();

    // ── Single-session dispatch (server pool) ──────────────
    // The router resolves the board slot by src and passes
    // `SessionLoc::Server(i)`. The frame already belongs to that session —
    // the C-tab multi-tab collision gates (active_remotes / dm_sent) don't
    // apply. The session resolves through the pool so its effects, timers,
    // and emits all land on the server session (invisible → no UI noise).
    if let Some(loc) = target {
        let SessionLoc::Server(i) = loc else {
            return;
        };
        // Disjoint-field destructure — the borrow checker won't split the
        // MutexGuard deref for session + store together (bbs_link pattern).
        let TcpClient { bbs, .. } = &mut *c;
        let BbsRuntime {
            server_sessions,
            store: bbs_store,
            cfg: bbs_cfg,
            ..
        } = bbs;
        let Some(session) = server_sessions.get_mut(i).and_then(|o| o.as_mut()) else {
            return;
        };
        // Every handler gates on `ctx.dest == callsign && ctx.dest_ssid ==
        // ssid`, so a server session must dispatch as the address the peer
        // dialed — the board callsign for the board, the operator's own
        // callsign for a direct-chat listener. (Default config: board =
        // station-1, e.g. KK6SEN-1 vs station KK6SEN.)
        let (local_call, local_ssid) = session.my_identity(&my_callsign, my_ssid);
        let ctx = FrameCtx {
            src,
            src_ssid,
            dest,
            dest_ssid,
            control,
            info,
            frame_type,
            digis,
            pf: (control & 0x10) != 0,
            is_command: !src_c_bit,
            is_iframe: ax25::is_iframe_ctl(control),
            is_sframe: (control & 0x03) == 0x01,
            is_uframe: (control & 0x03) == 0x03,
            nr_field: (control >> 5) & 0x07,
        };
        // A server session in state 0 needs the BBS store/config to queue
        // its banner + prompt (A4 accept). Other states don't touch it.
        let bbs_ctx = bbs_store.as_mut().map(|store| (store, &*bbs_cfg));
        // Server single-session path: no other live sessions to suppress DMs
        // against, so use fresh empties (the C-tab loop passes pool-wide state).
        let mut dm_sent = false;
        let active_remotes: Vec<(String, u8)> = Vec::new();
        dispatch_state(
            session,
            &ctx,
            &mut deferred,
            client_arc,
            app_handle,
            &local_call,
            local_ssid,
            &active_remotes,
            &mut dm_sent,
            bbs_ctx,
        );
        deferred
            .execute(&mut c, client_arc, app_handle, &local_call, local_ssid)
            .await;
        return;
    }

    // Collect remotes owned by ANY live session (every state except
    // Disconnected) so disconnected sessions never respond for frames that
    // another session handles. Previously only `Connected` was counted, so
    // during TimerRecovery / AwaitingConnect / AwaitingDisconnect windows
    // the gate opened and idle tabs flooded the remote with DM (one per tab).
    let active_remotes: Vec<(String, u8)> = c
        .info
        .sessions
        .iter()
        .filter(|s| s.state != Ax25ConnState::Disconnected)
        .map(|s| (s.remote.clone(), s.remote_ssid))
        .collect();

    // Cap spontaneous DM responses at one per frame — a frame belongs to one
    // session; duplicate tabs bound to the same remote must not each answer.
    let mut dm_sent = false;

    for session in &mut c.info.sessions {
        let ctx = FrameCtx {
            src,
            src_ssid,
            dest,
            dest_ssid,
            control,
            info,
            frame_type,
            digis,
            pf: (control & 0x10) != 0,
            is_command: !src_c_bit,
            is_iframe: ax25::is_iframe_ctl(control),
            is_sframe: (control & 0x03) == 0x01,
            is_uframe: (control & 0x03) == 0x03,
            nr_field: (control >> 5) & 0x07,
        };
        // Path gate: a connected C-tab session only populates from frames
        // that match its configured via path (the digipeater closest to us).
        // e.g. "KK6SEN -> COOL via KBANN" only drives from COOL frames that
        // arrive via KBANN, not copies heard direct.
        if !session.path_accepts(&ctx) {
            continue;
        }
        // C-tab dispatch: no BBS store/config — server sessions are routed
        // separately; Client role ignores bbs_ctx.
        dispatch_state(
            session,
            &ctx,
            &mut deferred,
            client_arc,
            app_handle,
            &my_callsign,
            my_ssid,
            &active_remotes,
            &mut dm_sent,
            None,
        );
    }

    // ── Execute deferred operations ──────────────────────────
    //
    // These are collected during the session loop but executed here
    // to avoid holding a mutable borrow on a session while also
    // borrowing other parts of the client.
    deferred
        .execute(&mut c, client_arc, app_handle, &my_callsign, my_ssid)
        .await;
}
