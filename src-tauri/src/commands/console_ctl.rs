// ── Command layer: local consoles ──────────────────────────
//
// The TNC command console and the PBBS admin console. Both are local: neither
// needs a live TNC link.

use super::*;

/// Open a command console on a serial TNC and return the text the TNC produced
/// on the way to its prompt (banner + `cmd:`). Everything after that arrives on
/// the `tnc-console-data` event stream.
pub async fn tnc_console_open_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
    device: String,
    baud: u32,
) -> Result<String, String> {
    if serial_device_in_use(state, &device).await {
        return Err(format!(
            "{device} is in use by a KISS connection — disconnect it before opening the TNC console"
        ));
    }
    crate::link::console::open_path(&device, baud, app_handle).await
}

/// Send one command line to the TNC console. Write-only — the reply comes back
/// on the `tnc-console-data` stream (a `C` can take a whole FRACK interval to
/// answer, and its banner must not wait for the next keystroke).
pub async fn tnc_console_send_impl(line: String) -> Result<String, String> {
    crate::link::console::send_line(&line).await
}

/// Send the TNC's own command character (Ctrl-C, `COMMAND $03`) with no
/// terminator — how you get `cmd:` back while connected, or leave a node's
/// prompt. The input field cannot carry a control byte.
pub async fn tnc_console_ctrl_c_impl() -> Result<(), String> {
    crate::link::console::write_raw(b"\x03").await
}

/// Write raw bytes to the TNC console with no terminator and no buffering — the
/// console's normal write path. The UI sends one keystroke (or a paste) at a
/// time so the TNC's own line editing and `ECHO ON` behave like a real terminal;
/// the echoed bytes come back on the `tnc-console-data` stream.
pub async fn tnc_console_write_impl(text: String) -> Result<(), String> {
    crate::link::console::write_raw_str(&text).await
}

/// Close the console. With `enter_kiss`, the TNC is put back into KISS first.
pub async fn tnc_console_close_impl(enter_kiss: bool) -> Result<String, String> {
    crate::link::console::close(enter_kiss).await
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
pub(crate) async fn ensure_admin_console<'a>(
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

pub async fn pbbs_admin_open_impl(
    state: &session::AppState,
    app_handle: crate::app::Out,
) -> Result<PbbsAdminView, String> {
    pbbs_admin_reset_impl(state, app_handle).await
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
                .bbs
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
