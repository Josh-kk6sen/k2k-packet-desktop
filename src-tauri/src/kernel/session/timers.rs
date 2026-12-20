// ── Session timers ─────────────────────────────────────────────
//
// Part of the `kernel::session` module (split for readability). Re-exported
// by the module root, so `crate::session::X` resolves exactly as before.

use super::*;

// ── Kernel-Faithful Helpers (Linux net/ax25 semantics) ────
//
// These replicate the Linux kernel AX.25 implementation (ax25_subr.c,
// ax25_std_timer.c, ax25_std_subr.c) so this build behaves like the kernel
// stack that pyham_ax25 sits on.

/// Kernel `ax25_calculate_t1` with default linear backoff (AX25_DEF_BACKOFF=1):
///   t  = 2 + 2*n2count
///   T1 = t * rtt,  where rtt is initialized to T1/2 (af_ax25.c fillin_cb)
/// → n2count=0 gives t1_ms, n2count=1 gives 2×t1_ms, n2count=2 gives 3×t1_ms …
/// (Kernel RTT adaptation is not replicated — rtt stays at the T1/2 default.)
pub fn kernel_t1_ms(t1_ms: u64, n2count: u8) -> u64 {
    let t = 2u64 + 2 * (n2count as u64);
    (t1_ms / 2).max(1) * t
}

/// Kernel `ax25_validate_nr`: is N(R) within [V(A) .. V(S)] inclusive (mod 8)?
/// With a single outstanding frame (window=1): V(A) = pending_ns if pending,
/// otherwise V(A) == V(S).
pub fn nr_valid(session: &Ax25Session, nr: u8) -> bool {
    let vs = session.ns;
    let Some(mut vc) = session.pending_ns else {
        return nr == vs;
    };
    loop {
        if nr == vc {
            return true;
        }
        if vc == vs {
            break;
        }
        vc = (vc + 1) & 0x07;
    }
    nr == vs
}

/// Does N(R)=nr acknowledge our outstanding frame (kernel `frames_acked`)?
/// With window=1 the single pending frame is acked iff nr == V(S).
pub fn nr_acks_pending(session: &Ax25Session, nr: u8) -> bool {
    session.pending_ns.is_some() && nr == session.ns
}

/// Kernel `ax25_std_transmit_enquiry` / `ax25_std_t3timer`: send RR (or RNR)
/// with P=1 as a COMMAND frame. This is a poll, not an ack.
pub async fn send_rr_enquiry(
    c: &mut TcpClient,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) -> bool {
    let Some(s) = c.session_ref(loc) else {
        return false;
    };
    let (remote, remote_ssid, digis, nr) = (s.remote.clone(), s.remote_ssid, s.digis.clone(), s.nr);
    // A Server-role session polls as the address the peer dialed (board
    // callsign, or the operator's callsign for a chat listener).
    let (my_call, my_ssid) = s.my_identity(&c.callsign, c.ssid);
    let rr_control = 0x11 | (nr << 5);
    let mut rr_frame =
        ax25::encode_ax25_header(&remote, remote_ssid, &my_call, my_ssid, true, &digis);
    rr_frame.push(rr_control);
    // Emit via the raw-frame parser so the digipeater path AND the F-bit show
    // correctly (consistent with how every other sent frame is displayed).
    emit_tx_frame(app_handle.as_ref(), &rr_frame);
    kiss::send_kiss(c, &rr_frame).await.is_ok()
}

// ── T2 ACK Delay Timer ───────────────────────────────────
//
// Per AX.25 §2.5.4.2, when we receive an I-frame we should not respond
// with RR immediately — we wait T2 milliseconds in case more I-frames
// arrive. All I-frames received during T2 get a single RR sent at the end.
// This is called "ACK batching" or "T2 delayed ACK".

/// Spawn a task that waits T2 ms, then sends an RR with the session's latest N(R).
/// If the client sets rr_pending = false before the timer fires (e.g. because
/// another path sent an RR), no RR is sent.
pub fn spawn_t2_timer(
    client: Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Read T2 from the client's configured value
        let t2_ms = {
            let c = client.lock().await;
            c.ax25.t2_ms
        };
        tokio::time::sleep(std::time::Duration::from_millis(t2_ms)).await;
        let mut c = client.lock().await;
        let Some(s) = c.session_ref(loc) else {
            return;
        };
        if !s.rr_pending {
            return;
        }

        // Clone all data we need before any mutable borrows
        let remote = s.remote.clone();
        let remote_ssid = s.remote_ssid;
        let digis = s.digis.clone();
        let nr = s.rr_target_nr;

        // Clear pending flag (no longer borrowing session)
        if let Some(s) = c.session_mut(loc) {
            s.rr_pending = false;
        }

        // Server-role sessions ack as the address the peer dialed.
        let (my_call, my_ssid) = {
            let Some(s) = c.session_ref(loc) else {
                return;
            };
            s.my_identity(&c.callsign, c.ssid)
        };

        // Build and send RR with current N(R)
        let rr_control = 0x01 | (nr << 5);
        let mut rr_frame =
            ax25::encode_ax25_header(&remote, remote_ssid, &my_call, my_ssid, false, &digis);
        rr_frame.push(rr_control);
        let ah = c.app_handle.clone();
        if let Some(ah_ref) = ah.as_ref() {
            emit_tx_frame(ah_ref.as_ref(), &rr_frame);
        }
        send_frame_logged(&mut c, &rr_frame).await;
    })
}

// ── T3 Keep-Alive Timer ──────────────────────────────────
//
// Per AX.25 §2.5.7, if no frames are received within T3 seconds,
// we send an RR with the P-bit set to probe the link.
// If no response, we conclude the link is dead and disconnect.

/// Kernel T1 delay for a session's current state; None when there's
/// nothing left to supervise (acked, disconnected, or nothing pending).
///
/// Also returns None when the client's port has been torn down
/// (`info.connected == false`) — a surviving recovery timer must not keep
/// polling (and transmitting RR enquiries) on a disconnected TNC.
async fn recovery_delay_ms(
    client_arc: &Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    t1_ms: u64,
) -> Option<u64> {
    let c = client_arc.lock().await;
    if !c.info.connected {
        return None;
    }
    let s = c.session_ref(loc)?;
    match s.state {
        Ax25ConnState::Connected if s.pending_ns.is_some() => Some(t1_ms),
        Ax25ConnState::TimerRecovery => Some(kernel_t1_ms(t1_ms, s.n2count)),
        _ => None,
    }
}

/// Spawn the T1 recovery timer for a session if none is running.
///
/// The `TimerBank` is the idempotency authority: before spawning we reserve a
/// T1 deadline for this session. If one is already scheduled (duplicate
/// request), we return early — the bank reset the deadline, there is never a
/// second recovery task fighting the first (the design's duplicate-poller fix).
pub(crate) fn ensure_recovery_timer(
    c: &mut TcpClient,
    client_arc: &Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) {
    // Ask "is the supervisor actually alive?", NOT "is a handle stored?".
    // `Ax25Session::reset()` and the teardown paths `abort()` the task
    // without running its end-of-loop cleanup — and that cleanup is the only
    // place the TimerBank T1 reservation is released. A handle that is
    // finished (or was aborted) must not block a fresh supervisor.
    let (idle, t1_ms) = {
        let Some(s) = c.session_ref(loc) else {
            return;
        };
        let idle = match &s.retry_handle {
            Some(h) => h.is_finished(),
            None => true,
        };
        (idle, c.ax25.t1_ms)
    };
    if !idle {
        return;
    }
    // Drop any reservation left behind by an aborted supervisor BEFORE
    // reserving: `schedule_in` reports "already scheduled" for a stale slot,
    // and bailing there is what left the next outstanding I-frame with no
    // supervision at all (no RR poll, no N2 -> DM, UI waits forever).
    let id = crate::kernel::timers::TimerID::new(crate::kernel::timers::TimerKind::T1, loc);
    c.timers.cancel(id);
    c.timers
        .schedule_in(id, std::time::Duration::from_millis(t1_ms));
    let handle = spawn_recovery_timer(client_arc.clone(), loc, app_handle);
    if let Some(s) = c.session_mut(loc) {
        s.retry_handle = Some(handle);
    }
}

/// Spawn a keep-alive monitor task for a connected session.
///
/// Kernel-faithful (ax25_std_t3timer): when no frames have been received
/// within T3, send ONE RR enquiry (P=1, COMMAND) and enter TimerRecovery —
/// the T1 recovery timer then governs the polling cadence and N2 limit.
/// (The kernel restarts T3 at all-acked points; we approximate by resetting
/// the idle clock on any received frame.)
pub fn spawn_keepalive(
    client: Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) -> tokio::task::JoinHandle<()> {
    let app_handle = app_handle.clone();
    tokio::spawn(async move {
        // Read timing values from the client. T1/N2 ride along so the retry
        // indicator can be published the moment the probe goes out.
        let (ka_check_ms, t3_ms, t1_ms, n2_max) = {
            let c = client.lock().await;
            (
                c.ax25.ka_check_ms,
                c.ax25.t3_ms,
                c.ax25.t1_ms,
                c.ax25.n2_max,
            )
        };
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(ka_check_ms)).await;
            let mut c = client.lock().await;
            let Some(s) = c.session_ref(loc) else {
                break;
            };
            if s.state != Ax25ConnState::Connected {
                break; // Session disconnected or moved — stop monitoring
            }
            let last_rx = s.last_rx_time;
            let should_probe = match last_rx {
                Some(t) => t.elapsed().as_millis() as u64 >= t3_ms,
                None => true, // Never received anything — probe anyway
            };
            if should_probe {
                // Kernel ax25_std_t3timer: n2count = 0; transmit_enquiry; state = 4.
                // The T1 recovery timer takes over supervision from here.
                {
                    let Some(s) = c.session_mut(loc) else {
                        break;
                    };
                    s.n2count = 0;
                }
                let ok = send_rr_enquiry(&mut c, loc, &app_handle).await;
                if ok {
                    {
                        let Some(s) = c.session_mut(loc) else {
                            break;
                        };
                        s.state = Ax25ConnState::TimerRecovery;
                    }
                    ensure_recovery_timer(&mut c, &client, loc, &app_handle);
                    // Publish the retry indicator NOW, not one T1 later: this
                    // probe is already the first unanswered poll, so without it
                    // the tab looks idle for up to a full T1 right after the
                    // app has noticed the peer went quiet. `retry 0` matches the
                    // I-frame send path (armed, first T1 pending); the recovery
                    // timer's own ticks then count 1..N2.
                    let (invisible, label) = {
                        let Some(s) = c.session_ref(loc) else {
                            break;
                        };
                        let label = if s.pending_text.trim().is_empty() {
                            ax25::fmt_call(&s.remote, s.remote_ssid)
                        } else {
                            s.pending_text.clone()
                        };
                        (s.invisible, label)
                    };
                    drop(c);
                    if !invisible {
                        app_handle.emit(
                            "session-retry",
                            serde_json::json!({
                                "tab": loc.index(),
                                "retry": 0,
                                "max": n2_max,
                                "text": label,
                                "t1_ms": t1_ms,
                            }),
                        );
                    }
                }
                break;
            }
        }
    })
}

/// Kernel T1 recovery timer (ax25_std_t1timer_expiry semantics).
///
/// Supervises one session while an I-frame is unacknowledged or the session is
/// in TimerRecovery. Fires on the kernel T1 schedule with linear backoff. In
/// Connected with a pending frame it sets n2count = 1, sends an RR enquiry
/// (P=1, COMMAND) and enters TimerRecovery (kernel state 3 → 4). In
/// TimerRecovery it increments n2count; past N2 it sends DM(P=1, RESPONSE) and
/// disconnects, otherwise it sends another RR enquiry. Exits when the frame is
/// acked or the session leaves these states.
///
/// NOTE: unlike the old app (which retransmitted the I-frame on every T1),
/// the kernel polls first and only retransmits when the peer's reply shows
/// frames still unacknowledged (handled in run_state_machine via
/// Effect::SendPending).
pub fn spawn_recovery_timer(
    client_arc: Arc<Mutex<TcpClient>>,
    loc: SessionLoc,
    app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
) -> tokio::task::JoinHandle<()> {
    let app_handle = app_handle.clone();
    tokio::spawn(async move {
        let (t1_ms, n2_max) = {
            let c = client_arc.lock().await;
            (c.ax25.t1_ms, c.ax25.n2_max)
        };
        loop {
            // Kernel T1 delay for the current state; None means the session
            // is acked or moved on — nothing left to supervise.
            let Some(delay_ms) = recovery_delay_ms(&client_arc, loc, t1_ms).await else {
                break;
            };
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;

            let mut c = client_arc.lock().await;
            let (state, pending) = {
                let Some(s) = c.session_ref(loc) else {
                    break;
                };
                (s.state.clone(), s.pending_ns.is_some())
            };
            match state {
                Ax25ConnState::Connected if pending => {
                    // Kernel state 3 T1 expiry: n2count = 1; transmit_enquiry; state 4
                    {
                        let Some(s) = c.session_mut(loc) else {
                            break;
                        };
                        s.n2count = 1;
                    }
                    let _ = send_rr_enquiry(&mut c, loc, &app_handle).await;
                    {
                        let Some(s) = c.session_mut(loc) else {
                            break;
                        };
                        s.state = Ax25ConnState::TimerRecovery;
                        if !s.invisible {
                            app_handle.emit(
                                "session-retry",
                                serde_json::json!({
                                    "tab": loc.index(),
                                    "retry": s.n2count,
                                    "max": n2_max,
                                    "text": s.pending_text,
                                    "t1_ms": t1_ms,
                                }),
                            );
                        }
                    }
                }
                Ax25ConnState::TimerRecovery => {
                    // Clone everything we need from the session FIRST — the
                    // accessor borrows all of `c`, so disjoint-field
                    // splitting does not work through it (see
                    // rust-borrow-splitting-tcpclient.md).
                    let (n2count, remote, remote_ssid, digis, invisible, role) = {
                        let Some(s) = c.session_ref(loc) else {
                            break;
                        };
                        (
                            s.n2count,
                            s.remote.clone(),
                            s.remote_ssid,
                            s.digis.clone(),
                            s.invisible,
                            s.role,
                        )
                    };
                    if n2count >= n2_max {
                        // Kernel state 4 T1 expiry with n2count == N2:
                        // DM(P=1, RESPONSE) then disconnect (ETIMEDOUT).
                        // Server-role sessions DM as the address the peer dialed.
                        let (my_call, my_ssid) = {
                            let Some(s) = c.session_ref(loc) else {
                                break;
                            };
                            s.my_identity(&c.callsign, c.ssid)
                        };
                        let dm = ax25::build_ax25_frame(
                            &remote,
                            remote_ssid,
                            &my_call,
                            my_ssid,
                            0x1F,
                            0xF0,
                            &[],
                            &digis,
                            false,
                        );
                        emit_tx_frame(app_handle.as_ref(), &dm);
                        send_frame_logged(&mut c, &dm).await;
                        if let Some(s) = c.session_mut(loc) {
                            s.state = Ax25ConnState::Disconnected;
                            s.pending_ns = None;
                        }
                        // Free the server-pool slot so a timeout-DM'd board
                        // user doesn't hold a slot forever (pool exhaustion).
                        // Mirrors the peer-DISC/board-hangup teardown: abort
                        // the session's timers, then release the slot. C-tab
                        // sessions are permanent and must NOT be freed.
                        if role == SessionRole::Server {
                            if let SessionLoc::Server(i) = loc {
                                if let Some(s) = c.bbs.server_sessions.get_mut(i) {
                                    if let Some(h) =
                                        s.as_mut().and_then(|x| x.keepalive_handle.take())
                                    {
                                        h.abort();
                                    }
                                    if let Some(h) = s.as_mut().and_then(|x| x.retry_handle.take())
                                    {
                                        h.abort();
                                    }
                                }
                                c.bbs.server_sessions[i] = None;
                            }
                        }
                        if !invisible {
                            app_handle.emit(
                                "session-disconnected",
                                serde_json::json!({
                                    "tab": loc.index(),
                                    "reason": "Retry limit exceeded (T1 recovery)",
                                }),
                            );
                        }
                        break;
                    }
                    if let Some(s) = c.session_mut(loc) {
                        s.n2count += 1;
                    }
                    let _ = send_rr_enquiry(&mut c, loc, &app_handle).await;
                    let (retry, pending_text, invisible) = {
                        let Some(s) = c.session_ref(loc) else {
                            break;
                        };
                        (s.n2count, s.pending_text.clone(), s.invisible)
                    };
                    if !invisible {
                        app_handle.emit(
                            "session-retry",
                            serde_json::json!({
                                "tab": loc.index(),
                                "retry": retry,
                                "max": n2_max,
                                "text": pending_text,
                                "t1_ms": t1_ms,
                            }),
                        );
                    }
                }
                _ => break,
            }
        }
        // Clear the handle so a new recovery timer can be spawned. Also
        // release the TimerBank T1 slot for this session: the slot would
        // otherwise stay reserved, so the NEXT ensure_recovery_timer would
        // see `schedule_in → reserved=true` and bail without spawning a
        // fresh timer — leaving the next outstanding I-frame unsupervised
        // (the one-time-latch retransmission freeze).
        let mut c = client_arc.lock().await;
        if let Some(s) = c.session_mut(loc) {
            s.retry_handle = None;
        }
        c.timers.cancel(crate::kernel::timers::TimerID::new(
            crate::kernel::timers::TimerKind::T1,
            loc,
        ));
    })
}
