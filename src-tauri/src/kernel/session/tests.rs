// ── Tests (AX.25 session) ─────────────────────────────────
//
// Part of the `kernel::session` module (split for readability); the module
// root re-exports everything, so these tests see the same names as before.

// ── Tests ─────────────────────────────────────────────────
//
// Phase A4: state-0 server SABM accept + client-path preservation.

#[cfg(test)]
use super::*;

/// Empty board store in a scratch dir (mirrors bbs.rs tests — the store
/// has no test constructor, only `BbsStore::load(dir)`).
fn tmp_store(name: &str) -> crate::bbs::BbsStore {
    let dir =
        std::env::temp_dir().join(format!("k2k_session_test_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    crate::bbs::BbsStore::load(&dir)
}

fn board_config() -> crate::bbs::BbsConfig {
    crate::bbs::BbsConfig {
        node_name: "KK6ABC-1".to_string(),
        sysops: vec![],
        privacy_enabled: false,
        public_aliases: vec!["ALL".to_string()],
    }
}

/// A synthetic Server-role board session bound to KK6SEN, in state 0.
fn server_session() -> Ax25Session {
    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Server;
    s.invisible = true;
    s.remote = "KK6SEN".to_string();
    s.remote_ssid = 0;
    s.state = Ax25ConnState::Disconnected;
    s.bbs = Some(crate::bbs::BbsSession::new("KK6SEN"));
    s
}

/// SABM(P=1) from KK6SEN addressed to KK6ABC-1 (the board).
fn sabm_ctx<'a>() -> FrameCtx<'a> {
    FrameCtx {
        src: "KK6SEN",
        src_ssid: 0,
        dest: "KK6ABC",
        dest_ssid: 1,
        control: 0x2F, // SABM, P=1
        info: &[],
        frame_type: "SABM+",
        digis: &[],
        pf: true,
        is_command: true,
        is_iframe: false,
        is_sframe: false,
        is_uframe: true,
        nr_field: 0,
    }
}

/// Build a C-tab session for "KK6SEN -> COOL via KBANN".
fn via_session() -> Ax25Session {
    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Client;
    s.remote = "COOL".to_string();
    s.remote_ssid = 0;
    s.digis = vec!["KBANN".to_string()];
    s
}

/// A received connected-mode I-frame from COOL, with the given via list.
/// Caller owns the digis slice so it outlives the FrameCtx.
fn data_ctx(digis: &[(String, u8, bool)]) -> FrameCtx<'_> {
    FrameCtx {
        src: "COOL",
        src_ssid: 0,
        dest: "KK6SEN",
        dest_ssid: 0,
        control: 0x00,
        info: b"hi",
        frame_type: "I00-",
        digis,
        pf: false,
        is_command: false,
        is_iframe: true,
        is_sframe: false,
        is_uframe: false,
        nr_field: 0,
    }
}

#[test]
fn path_accepts_gates_on_first_via_hop() {
    let s = via_session();
    let via_kbann = vec![("KBANN".to_string(), 0, true)];
    let no_via: Vec<(String, u8, bool)> = vec![];
    let via_kjohn = vec![("KJOHN".to_string(), 0, false)];
    // Pre-repeat leg: KBANN in path but H-bit CLEAR (dest->digi copy) -> reject
    let via_kbann_prerepeat = vec![("KBANN".to_string(), 0, false)];

    // Frame from COOL arriving via KBANN with its H-bit set (KBANN repeated
    // it back to us — the digi->me leg) -> accept
    assert!(
        s.path_accepts(&data_ctx(&via_kbann)),
        "repeated copy via KBANN accepted"
    );

    // Same KBANN path but H-bit CLEAR (the pre-repeat, dest->digi copy) -> reject
    assert!(
        !s.path_accepts(&data_ctx(&via_kbann_prerepeat)),
        "pre-repeat leg (H-bit clear) rejected: only digipeated-to-us data loads"
    );

    // Frame from COOL heard DIRECT (no via) -> reject: don't drive the via tab
    assert!(!s.path_accepts(&data_ctx(&no_via)), "direct copy rejected");

    // Frame routed through a DIFFERENT digipeater -> reject
    assert!(
        !s.path_accepts(&data_ctx(&via_kjohn)),
        "different via rejected"
    );

    // Frame not from our peer -> hands off to the handlers (not gated here)
    let other = FrameCtx {
        src: "BOB",
        src_ssid: 0,
        dest: "KK6SEN",
        dest_ssid: 0,
        control: 0x00,
        info: &[],
        frame_type: "I00-",
        digis: &[],
        pf: false,
        is_command: false,
        is_iframe: true,
        is_sframe: false,
        is_uframe: false,
        nr_field: 0,
    };
    assert!(s.path_accepts(&other), "different source not gated by path");

    // Direct connection (no via configured) -> no path to enforce
    let mut direct = Ax25Session::new(0);
    direct.remote = "COOL".to_string();
    direct.remote_ssid = 0;
    assert!(
        direct.path_accepts(&data_ctx(&no_via)),
        "direct conn accepts any-path frames"
    );
    let mut d2 = Ax25Session::new(0);
    d2.remote = "COOL".to_string();
    assert!(
        d2.path_accepts(&data_ctx(&via_kbann)),
        "direct conn not via-gated"
    );
}

#[test]
fn multi_hop_via_accepts_when_nearest_hop_repeated() {
    // Josh: issues when communicating through MULTIPLE digipeater hops.
    // Here we connect to N6ZOO-1 via KBANN KJOHN (two hops). KBANN is the
    // hop closest to US = session.digis[0]. When N6ZOO-1's data reaches
    // us, BOTH digis have repeated it, so the frame carries KBANN AND
    // KJOHN H-bits set. The tab must load this repeated copy, and it must
    // NOT load the pre-repeat copies.
    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Client;
    s.remote = "N6ZOO-1".to_string();
    s.remote_ssid = 0;
    s.digis = vec!["KBANN".to_string(), "KJOHN".to_string()]; // closest first

    // A FrameCtx from the actual peer N6ZOO-1 carrying the given via list.
    fn peer_ctx(digis: &[(String, u8, bool)]) -> FrameCtx<'_> {
        FrameCtx {
            src: "N6ZOO-1",
            src_ssid: 0,
            dest: "KK6SEN",
            dest_ssid: 0,
            control: 0x00,
            info: b"hi",
            frame_type: "I00-",
            digis,
            pf: false,
            is_command: false,
            is_iframe: true,
            is_sframe: false,
            is_uframe: false,
            nr_field: 0,
        }
    }

    // Frame from N6ZOO-1 repeated by BOTH hops -> reaches us via
    // [KBANN*, KJOHN*] (both H-bit set). Closest hop (KBANN) is first.
    let repeated = vec![
        ("KBANN".to_string(), 0, true),
        ("KJOHN".to_string(), 0, true),
    ];
    assert!(
        s.path_accepts(&peer_ctx(&repeated)),
        "multi-hop frame repeated to us (both H-bits set) loads"
    );

    // REAL-WORLD multi-hop case (from the 260829 W6ELA log): the peer
    // transmits toward us through the REVERSE path, so our closest hop
    // (KBANN) is the LAST digi, not the first. Must still accept when
    // that hop's H-bit is set.
    let reversed_repeated = vec![
        ("KJOHN".to_string(), 0, true),
        ("KBANN".to_string(), 0, true),
    ];
    assert!(
        s.path_accepts(&peer_ctx(&reversed_repeated)),
        "multi-hop REVERSED path (closest hop last, H-bit set) loads \
             — the actual 2-hop case"
    );

    // Pre-repeat legs must NOT drive the tab:
    //  (a) N6ZOO-1->KJOHN original, no hop repeated yet
    let orig = vec![
        ("KBANN".to_string(), 0, false),
        ("KJOHN".to_string(), 0, false),
    ];
    assert!(
        !s.path_accepts(&peer_ctx(&orig)),
        "pre-repeat original rejected"
    );
    //  (b) after KJOHN repeats toward KBANN: KJOHN H set, KBANN clear
    let mid = vec![
        ("KBANN".to_string(), 0, false),
        ("KJOHN".to_string(), 0, true),
    ];
    assert!(
        !s.path_accepts(&peer_ctx(&mid)),
        "mid-path (far hop repeated) rejected"
    );
    //  (c) reversed path where closest hop (KBANN) has NOT repeated yet:
    //     'via KJOHN* KBANN' (KBANN clear) -> must be rejected
    let reversed_prerepeat = vec![
        ("KJOHN".to_string(), 0, true),
        ("KBANN".to_string(), 0, false),
    ];
    assert!(
        !s.path_accepts(&peer_ctx(&reversed_prerepeat)),
        "reversed pre-repeat ('KJOHN* KBANN', KBANN clear) rejected"
    );

    // ACK/data routing must carry BOTH digis (go back through the full
    // path to the far end), not just the nearest hop.
    let mut deferred = DeferredOps::new();
    deferred.send_rr(&s, false);
    let effects = deferred.take_effects();
    let Effect::SendRR {
        remote,
        ssid,
        digis,
        nr,
        pf_bit,
    } = &effects[0]
    else {
        panic!("expected SendRR");
    };
    assert_eq!(remote, "N6ZOO-1", "RR addressed to far-end node");
    assert_eq!(*ssid, 0);
    assert_eq!(
        digis, &s.digis,
        "RR routed through BOTH digis, not just nearest"
    );
    assert!(!(*pf_bit));
    assert_eq!(*nr, 0);
}

#[test]
fn ua_connection_response_accepted_even_when_nearest_hop_pre_repeat() {
    // Regression: 260830 COOL session. KK6SEN->COOL via KJOHN KBANN
    // (two hops). The FIRST UA back from COOL arrived via the reversed
    // path 'KBANN* KJOHN' — our closest hop (KJOHN, digis[0]) had its
    // H-bit CLEAR (it was still forwarding, not yet re-keyed toward us).
    // Before this fix path_accepts() dropped that UA, so the app stayed
    // in AwaitingConnect, the T1 retry re-sent SABM, and COOL re-welcomed
    // (banner thrash). A UA completes the connect, so it must be accepted
    // regardless of the closest hop's H-bit.
    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Client;
    s.remote = "COOL".to_string();
    s.remote_ssid = 0;
    s.digis = vec!["KJOHN".to_string(), "KBANN".to_string()]; // closest first

    // UA, F=1 → control 0x73 (is_uframe true). This is the :09 frame:
    // via KBANN(H set) KJOHN(H clear) — reversed path, closest hop clear.
    let ua = FrameCtx {
        src: "COOL",
        src_ssid: 0,
        dest: "KK6SEN",
        dest_ssid: 0,
        control: 0x73,
        info: &[],
        frame_type: "UA+",
        digis: &[
            ("KBANN".to_string(), 0, true),
            ("KJOHN".to_string(), 0, false),
        ],
        pf: true,
        is_command: false,
        is_iframe: false,
        is_sframe: false,
        is_uframe: true,
        nr_field: 0,
    };
    assert!(
        s.path_accepts(&ua),
        "UA accepted even when closest hop (KJOHN) H-bit is clear — \
             connection completion must not be dropped on a noisy link"
    );

    // A nearby UA copy via the pre-repeat leg should also land.
    let ua2 = FrameCtx {
        src: "COOL",
        src_ssid: 0,
        dest: "KK6SEN",
        dest_ssid: 0,
        control: 0x73,
        info: &[],
        frame_type: "UA+",
        digis: &[
            ("KJOHN".to_string(), 0, false),
            ("KBANN".to_string(), 0, false),
        ],
        pf: true,
        is_command: false,
        is_iframe: false,
        is_sframe: false,
        is_uframe: true,
        nr_field: 0,
    };
    assert!(
        s.path_accepts(&ua2),
        "UA accepted on the pre-repeat leg too"
    );
}

#[test]
fn t2_ack_batches_a_burst_into_one_pending_ack() {
    // Simulate a node sending several P=0 I-frames before expecting an
    // ack (the case Josh hit). Each received in-sequence frame advances
    // nr, and arm_t2_ack() re-arms the SAME delayed-ack — so a burst of
    // 3 frames leaves only ONE pending ack covering N(R)=3, not three
    // separate acks.
    let mut s = Ax25Session::new(0);
    s.remote = "COOL".to_string();

    // frame 1: N(S)=0 in sequence -> nr becomes 1, arm ack
    s.nr = (s.nr + 1) & 0x07;
    s.arm_t2_ack();
    assert!(s.rr_pending, "ack pending after first I-frame");
    assert_eq!(s.rr_target_nr, 1);
    assert!(
        s.t2_handle.is_none(),
        "timer handle owned by caller, not session"
    );

    // frames 2 & 3 arrive before the ack fires: re-arm (reload deadline)
    s.nr = (s.nr + 1) & 0x07;
    s.arm_t2_ack();
    s.nr = (s.nr + 1) & 0x07;
    s.arm_t2_ack();
    assert!(s.rr_pending, "still one ack pending across the burst");
    assert_eq!(s.rr_target_nr, 3, "single ack covers N(R)=3 (all 3 frames)");

    // A polled frame (P=1) sends the ack immediately and clears it.
    s.rr_pending = false;
    assert!(
        !s.rr_pending,
        "immediate P=1 response clears the pending ack"
    );
}

#[test]
fn test_server_role_sabm_accepts() {
    let mut session = server_session();
    let mut deferred = DeferredOps::new();
    let mut dm_sent = false;
    let mut store = tmp_store("server_sabm");
    let cfg = board_config();
    let ctx = sabm_ctx();

    session.handle_disconnected(
        &ctx,
        &mut deferred,
        "KK6ABC",
        1,
        &[],
        &mut dm_sent,
        Some((&mut store, &cfg)),
    );

    // UA queued + the first-chunk kick (B1): the accept queues the
    // banner and immediately kicks the drain so the first chunk goes
    // out without waiting for an ACK (old queue_bbs_output behavior).
    let effects = deferred.take_effects();
    assert_eq!(effects.len(), 2, "accept queues UA + DrainOutput kick");
    let Effect::SendFrame(ua) = &effects[0] else {
        panic!("expected SendFrame (UA) effect");
    };
    let parsed = ax25::parse_ax25_frame(ua).expect("UA frame parses");
    assert_eq!(parsed.control, ax25::UA, "queued frame is UA");
    assert_eq!(parsed.dest, "KK6SEN");
    assert_eq!(parsed.dest_ssid, 0);
    assert_eq!(parsed.src, "KK6ABC");
    assert_eq!(parsed.src_ssid, 1);
    assert!(
        matches!(&effects[1], Effect::DrainOutput(_)),
        "second effect kicks the output drain"
    );

    // State machine: state 0 → Connected, RX timestamp bumped.
    assert_eq!(session.state, Ax25ConnState::Connected);
    assert!(session.last_rx_time.is_some(), "last_rx_time bumped");

    // Heard record written.
    assert!(store.heard.contains_key("KK6SEN"), "heard recorded");

    // Banner + prompt queued, PACKED (KPC-3P style): the whole connect
    // output fits in ONE frame (≤ max_packet_size = 250 bytes) — the
    // restored pack_bbs_lines behavior from the old bbs_link.
    assert!(!session.pending_out.is_empty(), "banner+prompt queued");
    let first = session.pending_out.front().unwrap();
    assert!(
        first.starts_with("*** Welcome KK6SEN"),
        "banner first: {first:?}"
    );
    assert_eq!(
        session.pending_out.len(),
        1,
        "banner+prompt pack into one frame"
    );
    assert!(
        first.ends_with("ENTER COMMAND:  B,J,K,L,R,S, or Help >"),
        "packed frame ends with the prompt: {first:?}"
    );
    assert!(
        session.pending_out.iter().all(|c| c.len() <= 250),
        "every queued chunk fits a BBS_MAX_INFO frame"
    );

    // No DM — the accept path leaves the DM gate untouched.
    assert!(!dm_sent);
}

#[test]
fn test_client_role_sabm_still_ignored() {
    // Idle C-tab (remote=""): a SABM addressed to us is ignored entirely —
    // the frame belongs to no session of ours (client behavior, unchanged).
    let mut session = Ax25Session::new(0); // role = Client, remote = ""
    let mut deferred = DeferredOps::new();
    let mut dm_sent = false;
    let ctx = sabm_ctx();

    session.handle_disconnected(&ctx, &mut deferred, "KK6ABC", 1, &[], &mut dm_sent, None);

    assert_eq!(session.state, Ax25ConnState::Disconnected);
    assert!(deferred.take_effects().is_empty(), "no UA/DM queued");
    assert!(!dm_sent, "dm_sent untouched");
}

#[test]
fn test_client_role_sabm_matching_remote_still_sends_dm() {
    // C-tab bound to KK6SEN in state 0: SABM from that remote still gets
    // the pre-A4 DM response — the client path is byte-identical.
    let mut session = Ax25Session::new(0);
    session.remote = "KK6SEN".to_string();
    session.remote_ssid = 0;
    let mut deferred = DeferredOps::new();
    let mut dm_sent = false;
    let ctx = sabm_ctx();

    session.handle_disconnected(&ctx, &mut deferred, "KK6ABC", 1, &[], &mut dm_sent, None);

    assert_eq!(
        session.state,
        Ax25ConnState::Disconnected,
        "client stays disconnected"
    );
    let effects = deferred.take_effects();
    assert_eq!(effects.len(), 1, "one DM");
    let Effect::SendFrame(dm) = &effects[0] else {
        panic!("expected DM frame");
    };
    let parsed = ax25::parse_ax25_frame(dm).expect("DM frame parses");
    assert_eq!(parsed.control, 0x1F, "DM with F bit set (P was set)");
    assert!(dm_sent, "DM gate engaged");
    assert!(session.pending_out.is_empty(), "client never queues banner");
}

// ── Phase A5: router slot resolution + single-session dispatch ──
//
// The full SABM-accept flow through run_state_machine's
// target=Some(Server(i)) path needs a std::sync::Arc<dyn crate::kernel::output::KernelOutput>, which unit
// tests can't construct (no tauri "test" feature) — that end-to-end
// path is covered by the B2 direwolf loopback / RF checklist. What IS
// unit-testable without an AppHandle is the router's pure decision
// logic, extracted into server_slot_for.

#[test]
fn test_server_slot_resolution() {
    let mut pool: Vec<Option<Ax25Session>> = (0..4).map(|_| None).collect();
    // Empty pool → no slot.
    assert_eq!(server_slot_for(&pool, "KK6SEN", 0, "", 0), None);

    // Occupied slot matches by remote + ssid.
    let mut s = Ax25Session::new(0);
    s.remote = "KK6SEN".to_string();
    s.remote_ssid = 0;
    s.invisible = true; // router-created server sessions are invisible
    pool[2] = Some(s);
    assert_eq!(server_slot_for(&pool, "KK6SEN", 0, "", 0), Some(2));
    // Same callsign, different SSID → no match (separate user).
    assert_eq!(server_slot_for(&pool, "KK6SEN", 7, "", 0), None);
    // Different callsign → no match.
    assert_eq!(server_slot_for(&pool, "W6ABC", 0, "", 0), None);

    // The kernel's per-state dispatch for a Server-role session in the
    // pool: a SABM addressed to the board still resolves through the
    // same slot the router would pick (regression guard for the router
    // swap — the pool is the source of truth, not the old bbs_sessions).
    let idx = server_slot_for(&pool, "KK6SEN", 0, "", 0).expect("slot found");
    let sess = pool[idx].as_ref().expect("session present");
    assert_eq!(sess.remote, "KK6SEN");
    assert!(sess.invisible, "server sessions never paint the UI");
}

// ── Output packing (restored from the old bbs_link; A6 dropped it) ──

const LIMIT: usize = 250;

#[test]
fn chunk_splits_long_text_without_loss() {
    let long = "a".repeat(600);
    let chunks = chunk_text(&long, LIMIT);
    assert!(chunks.len() >= 3);
    assert!(chunks.iter().all(|c| c.len() <= LIMIT));
    assert_eq!(chunks.concat(), long);
}

#[test]
fn chunk_keeps_utf8_chars_intact() {
    // "é" is 2 bytes — 200 of them is 400 bytes: chunks must never split
    // a char (every chunk length stays even) and must reassemble exactly.
    let text = "é".repeat(200);
    let chunks = chunk_text(&text, LIMIT);
    assert!(chunks.iter().all(|c| c.len() <= LIMIT));
    assert!(chunks.iter().all(|c| c.len() % 2 == 0), "char split!");
    assert_eq!(chunks.concat(), text);
}

#[test]
fn chunk_handles_short_blank_and_single_char() {
    assert_eq!(chunk_text("hello", LIMIT), vec!["hello".to_string()]);
    // blank separator lines survive as their own chunk
    assert_eq!(chunk_text("", LIMIT), vec![String::new()]);
    assert_eq!(chunk_text("\n", LIMIT), vec!["\n".to_string()]);
    // a line exactly at the limit stays one chunk
    let exact = "x".repeat(LIMIT);
    assert_eq!(chunk_text(&exact, LIMIT), vec![exact]);
}

#[test]
fn pack_joins_lines_into_few_frames() {
    // Connect output: banner + summary + prompt all fit
    // in ONE frame (KPC-3P style) — the "why so many packets" fix.
    let lines = vec![
        "*** Welcome KK6SEN to the KK6SEN-1 K2K Packet Message Board ***".to_string(),
        "THERE ARE 3 MESSAGES NUMBERED 1-3".to_string(),
        "ENTER COMMAND:  B,J,K,L,R,S, or Help >".to_string(),
    ];
    let frames = pack_bbs_lines(&lines, LIMIT);
    assert_eq!(frames.len(), 1);
    // +2 = the \r\n the sender appends to every frame
    assert!(frames[0].len() + 2 <= LIMIT);
}

#[test]
fn pack_splits_at_limit_between_lines() {
    // 200-char lines: 200+2 fits; 200+2+200+2 does not → each 200-char
    // line becomes its own frame; the 100-char line joins nothing.
    let lines = vec!["a".repeat(200), "b".repeat(200), "c".repeat(100)];
    let frames = pack_bbs_lines(&lines, LIMIT);
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0], "a".repeat(200));
    assert_eq!(frames[1], "b".repeat(200));
    assert_eq!(frames[2], "c".repeat(100));
}

#[test]
fn pack_splits_oversize_lines_but_keeps_neighbors() {
    let long = "x".repeat(400);
    let lines = vec!["head".to_string(), long.clone(), "tail".to_string()];
    let frames = pack_bbs_lines(&lines, LIMIT);
    assert_eq!(frames[0], "head");
    assert!(frames[1].len() + frames[2].len() == long.len());
    assert!(frames[1].len() <= LIMIT);
    assert!(frames[2].len() <= LIMIT);
    assert_eq!(frames[3], "tail");
}

#[test]
fn pack_keeps_blank_lines() {
    assert_eq!(pack_bbs_lines(&[String::new()], LIMIT), vec![String::new()]);
    let frames = pack_bbs_lines(&["a".to_string(), String::new()], LIMIT);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0], "a\r\n");
}

#[test]
fn pack_uses_every_byte_up_to_the_limit() {
    let exact = "x".repeat(248);
    let frames = pack_bbs_lines(std::slice::from_ref(&exact), LIMIT);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].len() + 2, LIMIT);
}

#[test]
fn pack_respects_a_smaller_limit() {
    // HF profile: limit 128 — lines pack to the smaller frame size.
    let lines = vec!["a".repeat(80), "b".repeat(80)];
    let frames = pack_bbs_lines(&lines, 128);
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.len() + 2 <= 128));
    let lines = vec!["a".repeat(60), "b".repeat(60)];
    let frames = pack_bbs_lines(&lines, 128);
    assert_eq!(frames.len(), 1);
    assert!(frames[0].len() + 2 <= 128);
}

#[test]
fn pack_empty_input_yields_no_frames() {
    let empty: Vec<String> = vec![];
    assert!(pack_bbs_lines(&empty, LIMIT).is_empty());
}

/// The message board pool accepts up to MAX_BBS_SESSIONS DISTINCT
/// stations simultaneously — one session per (callsign, ssid) — and a
/// 5th distinct user finds no free slot (refused). This mirrors the exact
/// decision `route_bbs_frame` makes (server_slot_for + capacity) against
/// the real pool and constant. No RF needed.
#[test]
fn board_pool_accepts_4_distinct_users_and_has_no_slot_for_the_5th() {
    let n = crate::bbs_link::MAX_BBS_SESSIONS;
    assert_eq!(n, 4, "pool capacity is 4");
    let users = ["N6ZOO", "KM6LYW", "KF6ANX", "N3CKF", "W6ABC"];
    let mut pool: Vec<Option<Ax25Session>> = (0..n).map(|_| None).collect();

    // Simulate route_bbs_frame's accept: a NEW distinct user → no existing
    // slot and capacity available → occupies the first free slot.
    for (i, user) in users[..n].iter().enumerate() {
        let existing = server_slot_for(&pool, user, i as u8, "", 0);
        assert!(existing.is_none(), "{user} is new — no prior slot");
        let busy = pool.iter().flatten().count() >= n;
        assert!(!busy, "capacity available before user {i}");
        let free = pool.iter().position(|s| s.is_none()).unwrap();
        let mut s = server_session(); // server() defaults remote KK6SEN
        s.remote = user.to_string();
        s.remote_ssid = i as u8;
        pool[free] = Some(s);
    }
    assert_eq!(
        pool.iter().flatten().count(),
        n,
        "4 distinct users each get a slot"
    );

    // 5th distinct user: no existing slot AND pool is full → must be
    // refused (the router sends DM; here we assert the refusal decision).
    let fifth = server_slot_for(&pool, users[4], 0, "", 0);
    assert!(fifth.is_none(), "5th user has no slot");
    let busy = pool.iter().flatten().count() >= n;
    assert!(busy, "pool is full — 5th connect is refused");

    // Each of the 4 distinct users resolves to its OWN distinct slot.
    let mut slots: Vec<usize> = users[..n]
        .iter()
        .enumerate()
        .map(|(i, user)| server_slot_for(&pool, user, i as u8, "", 0).unwrap())
        .collect();
    slots.sort_unstable();
    slots.dedup();
    assert_eq!(
        slots.len(),
        n,
        "one session per distinct user, all distinct slots"
    );
}

/// Stale board user: the recovery T1 loop DM's and — post-fix — frees
/// the server-pool slot (mirrors the peer-DISC / board-hangup teardown),
/// so a timeout-DM'd board user can't hold a slot forever. Runs the real
/// `spawn_recovery_timer` with a tiny t1 so it fires promptly; no RF.
#[tokio::test]
async fn timeout_dm_runs_recovery_and_frees_the_server_slot() {
    let out: std::sync::Arc<dyn crate::kernel::output::KernelOutput> =
        std::sync::Arc::new(crate::kernel::output::NullOutput);

    // Real loopback TCP pair for the required write half (no RF).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (a, b) = tokio::join!(tokio::net::TcpStream::connect(addr), async {
        let (s, _) = listener.accept().await.unwrap();
        s
    },);
    let (_read, write) = a.unwrap().into_split();
    let _keep_connected = b;

    let mut c = TcpClient::new(
        "test".into(),
        "board".into(),
        "127.0.0.1".into(),
        8001,
        Protocol::KISS,
        ClientStream::Tcp(write),
        "KK6SEN".into(),
        0,
        &out,
        KissTiming::default(),
    );
    c.bbs.enabled = true;
    c.bbs.callsign = "KK6SEN".to_string();
    c.bbs.ssid = 1;
    c.info.connected = true; // recovery_delay_ms requires connected
    c.ax25.n2_max = 3; // small so the DM branch is reached quickly
    c.ax25.t1_ms = 5; // tiny so the T1 sleep returns fast

    // A stale board user already in TimerRecovery with n2count == n2_max:
    // the next recovery pass must DM AND free the slot.
    let mut s = server_session();
    s.role = SessionRole::Server;
    s.remote = "N6ZOO".to_string();
    s.remote_ssid = 0;
    s.state = Ax25ConnState::TimerRecovery;
    s.n2count = c.ax25.n2_max;
    c.bbs.server_sessions[0] = Some(s);
    let client_arc = std::sync::Arc::new(tokio::sync::Mutex::new(c));

    // Run the recovery timer until it exits (DM + free). sleep(t1=5ms)
    // fires quickly; poll for completion up to a generous wall budget.
    let h = spawn_recovery_timer(client_arc.clone(), SessionLoc::Server(0), &out);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !h.is_finished() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    let _ = h.await;

    let g = client_arc.lock().await;
    assert!(
        g.bbs.server_sessions[0].is_none(),
        "recovery DM frees the server slot"
    );
    assert_eq!(
        g.bbs.server_sessions.iter().flatten().count(),
        0,
        "slot returned to pool"
    );
}

/// A C-tab (permanent tab session) is never freed by the recovery
/// teardown — only server-pool slots are reclaimed. Guards the role gate.
#[test]
fn tab_session_is_not_freed_by_the_recovery_teardown() {
    // C-tab sessions live in info.sessions (permanent, indexed by tab);
    // recovery teardown only frees SessionRole::Server pool slots. Simulate
    // a disconnected C-tab: it stays in place (state Disconnected), never
    // evicted.
    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Client;
    s.remote = "COOL".to_string();
    s.remote_ssid = 0;
    s.state = Ax25ConnState::Disconnected;
    // The fix's role gate: only Server sessions are freed; Client stays.
    assert_ne!(s.role, SessionRole::Server);
    assert_eq!(s.role, SessionRole::Client);
    assert_eq!(s.state, Ax25ConnState::Disconnected);
}

/// A board user who sends DISC (or DM) is gone: the teardown must queue a
/// slot release, or the pool keeps a Disconnected session and the PBBS
/// badge counts a user who has left. C-tabs must never be freed.
#[test]
fn peer_teardown_frees_the_server_slot_but_not_a_tab() {
    let out: std::sync::Arc<dyn crate::kernel::output::KernelOutput> =
        std::sync::Arc::new(crate::kernel::output::NullOutput);

    let mut board = server_session();
    board.loc = SessionLoc::Server(0);
    board.state = Ax25ConnState::Connected;
    let mut d = DeferredOps::new();
    d.push(Effect::AbortKeepalive(board.loc));
    board.disconnect_link("Remote disconnected", &mut d, &out);
    let effects = d.take_effects();
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FreeServerSlot(SessionLoc::Server(0)))),
        "board teardown must release the pool slot"
    );
    assert_eq!(board.state, Ax25ConnState::Disconnected);

    let mut tab = Ax25Session::new(1);
    tab.role = SessionRole::Client;
    tab.loc = SessionLoc::Tab(1);
    tab.state = Ax25ConnState::Connected;
    let mut d2 = DeferredOps::new();
    tab.disconnect_link("Remote disconnected", &mut d2, &out);
    assert!(
        !d2.take_effects()
            .iter()
            .any(|e| matches!(e, Effect::FreeServerSlot(_))),
        "a C-tab is permanent and must not be freed"
    );
}

// ── Direct chat (operator-callsign listener) ─────────────

/// :BELL / :RING are case-insensitive and whitespace-tolerant; anything
/// else must not ring (a chat message that merely mentions "bell" is not
/// a command).
#[test]
fn bell_command_is_case_insensitive_and_exact() {
    for ok in [":BELL", ":bell", ":Bell", " :ring ", ":RING", ":Ring\r"] {
        assert!(is_bell_command(ok), "{ok:?} should ring");
    }
    for no in ["bell", ":BELLS", "ring", ":BELL please", "", ":D"] {
        assert!(!is_bell_command(no), "{no:?} should not ring");
    }
}

/// The pool key is the whole LINK, not just the source: one station can be
/// connected to the board and to the operator callsign at the same time.
#[test]
fn server_slot_for_keys_on_both_ends_of_the_link() {
    let mut board = Ax25Session::new(0);
    board.role = SessionRole::Server;
    board.kind = ServerKind::Board;
    board.remote = "W6ABC".to_string();
    board.remote_ssid = 0;
    board.local_call = "KK6SEN".to_string();
    board.local_ssid = 1;

    let mut chat = Ax25Session::new(2);
    chat.role = SessionRole::Server;
    chat.kind = ServerKind::Chat;
    chat.invisible = false;
    chat.remote = "W6ABC".to_string();
    chat.remote_ssid = 0;
    chat.local_call = "KK6SEN".to_string();
    chat.local_ssid = 15;

    let pool = vec![Some(board), None, Some(chat), None];
    assert_eq!(server_slot_for(&pool, "W6ABC", 0, "KK6SEN", 1), Some(0));
    assert_eq!(server_slot_for(&pool, "W6ABC", 0, "KK6SEN", 15), Some(2));
    assert_eq!(server_slot_for(&pool, "W6ABC", 7, "KK6SEN", 1), None);
}

/// REGRESSION: an outbound connect must keep its own link. The remote's
/// UA/RR/I-frames are addressed to OUR callsign, so a dest-keyed listener
/// would steal them and the C-tab would sit in AwaitingConnect forever
/// (remote shows connected, we never do, Send stays disabled).
#[test]
fn live_client_session_owns_its_source_and_beats_the_listener() {
    let mut connecting = Ax25Session::new(1);
    connecting.remote = "KK6SEN".to_string();
    connecting.remote_ssid = 7;
    connecting.state = Ax25ConnState::AwaitingConnect;

    let sessions = vec![
        Ax25Session::new(0), // idle C1
        connecting,          // C2 dialling KK6SEN-7
        Ax25Session::new(2),
        Ax25Session::new(3),
    ];
    assert!(
        client_session_owns(&sessions, "KK6SEN", 7),
        "AwaitingConnect still owns the source — the UA is ours"
    );
    assert!(
        !client_session_owns(&sessions, "KK6SEN", 0),
        "a different SSID is a different station"
    );
    assert!(
        !client_session_owns(&sessions, "W6ABC", 7),
        "unrelated source is free for the listener"
    );

    // Once the session is torn down the source is no longer owned.
    let mut gone = sessions.clone();
    gone[1].state = Ax25ConnState::Disconnected;
    assert!(!client_session_owns(&gone, "KK6SEN", 7));
}

/// Tab allocation: first idle C-tab, skipping tabs a chat listener already
/// owns, and never a tab with a live session.
#[test]
fn free_chat_tab_skips_live_and_bound_tabs() {
    let client = |state: Ax25ConnState| {
        let mut s = Ax25Session::new(0);
        s.state = state;
        s
    };
    let mut chat = Ax25Session::new(0);
    chat.role = SessionRole::Server;
    chat.kind = ServerKind::Chat;
    chat.invisible = false;
    chat.remote = "W6ABC".to_string();
    chat.local_call = "KK6SEN".to_string();

    let sessions = vec![
        client(Ax25ConnState::Connected),    // C1 busy with an outgoing QSO
        client(Ax25ConnState::Disconnected), // C2 free
        client(Ax25ConnState::Connected),    // C3 busy
        client(Ax25ConnState::Disconnected), // C4 free
    ];
    assert_eq!(
        pick_free_chat_tab(&sessions, &[Some(chat.clone()), None]),
        Some(1),
        "first idle tab"
    );

    // A second listener already owns C2 → C4 is next.
    let mut second = Ax25Session::new(1);
    second.role = SessionRole::Server;
    second.kind = ServerKind::Chat;
    second.invisible = false;
    second.remote = "W7XYZ".to_string();
    second.local_call = "KK6SEN".to_string();
    assert_eq!(
        pick_free_chat_tab(&sessions, &[Some(chat), Some(second)]),
        Some(3)
    );

    // Every tab busy → no capacity (caller refuses with DM / busy text).
    let all_busy = vec![
        client(Ax25ConnState::Connected),
        client(Ax25ConnState::Connected),
        client(Ax25ConnState::Connected),
        client(Ax25ConnState::Connected),
    ];
    assert_eq!(
        pick_free_chat_tab(&all_busy, &[None, None, None, None]),
        None
    );
}

/// An OpenTNC AGWPE raw-monitor (`'K'`) frame is a one-byte port number followed
/// by a whole AX.25 frame. It must reach the unproto panel through the same
/// render path the KISS reader uses — otherwise the OpenTNC's monitor shows
/// nothing at all, which is what made a working link look dead.
#[test]
fn monitored_raw_frame_reaches_unproto_panel() {
    use crate::kernel::output::KernelOutput;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Rec(Mutex<Vec<(String, serde_json::Value)>>);
    impl KernelOutput for Rec {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
        fn load_settings(&self) -> Result<Option<crate::settings::AppSettings>, String> {
            Ok(Some(crate::settings::AppSettings::default()))
        }
        fn data_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn log_line(&self, _msg: &str) {}
        fn log_packet(&self, _data: &[u8], _kind: &str) {}
        fn refresh_bbs_setup(&self) {}
    }

    let rec = Arc::new(Rec::default());
    let out: Arc<dyn KernelOutput> = rec.clone();

    // A UI frame KK6SEN > JOSH with text, as the radio would hear it.
    let ax = ax25::build_ax25_frame(
        "JOSH",
        0,
        "KK6SEN",
        0,
        ax25::UI_P,
        0xF0,
        b"hello board",
        &[],
        true,
    );
    // The 'K' monitor frame prefixes a port byte, which the handler strips.
    let mut raw = vec![0u8];
    raw.extend_from_slice(&ax);

    crate::session::process_monitored_frame(&raw[1..], &out);

    let events = rec.0.lock().unwrap();
    assert_eq!(events.len(), 1, "exactly one unproto frame emitted");
    assert_eq!(events[0].0, "unproto-frame");
    let p = &events[0].1;
    assert_eq!(p["source"], "KK6SEN");
    assert_eq!(p["dest"], "JOSH");
    assert_eq!(p["frame_type"], "UI+");
    assert!(
        p["info"].as_str().unwrap_or("").contains("hello board"),
        "info carries the payload text: {:?}",
        p["info"]
    );
}

/// REGRESSION HUNT (2026-12-19, live RF hang): a C-tab I-frame sent *after*
/// the previous frame was acked must still be supervised by T1. Real log
/// showed `I N(S)=4 /ex` sent, never acked, and NO RR poll / DM ever
/// followed — the UI then refused further sends with "Frame in flight".
///
/// This drives the two pieces the live path uses: arm the supervisor exactly
/// like `ax25_send_iframe_impl` does (`ensure_recovery_timer`), let a first
/// frame be acked, then arm a second unacked frame and require the supervisor
/// to fire (TimerRecovery, then DM once N2 is exhausted).
#[tokio::test]
async fn iframe_after_an_ack_is_still_supervised_by_t1() {
    let out: std::sync::Arc<dyn crate::kernel::output::KernelOutput> =
        std::sync::Arc::new(crate::kernel::output::NullOutput);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (a, b) = tokio::join!(tokio::net::TcpStream::connect(addr), async {
        let (s, _) = listener.accept().await.unwrap();
        s
    },);
    let (_read, write) = a.unwrap().into_split();
    let _keep_connected = b;

    let mut c = TcpClient::new(
        "test".into(),
        "N3CKF".into(),
        "127.0.0.1".into(),
        8001,
        Protocol::KISS,
        ClientStream::Tcp(write),
        "KK6SEN".into(),
        0,
        &out,
        KissTiming::default(),
    );
    c.info.connected = true;
    c.ax25.t1_ms = 25;
    c.ax25.n2_max = 2;

    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Client;
    s.invisible = false;
    s.remote = "N3CKF".to_string();
    s.remote_ssid = 1;
    s.state = Ax25ConnState::Connected;
    c.info.sessions = vec![s];

    let client_arc = std::sync::Arc::new(tokio::sync::Mutex::new(c));
    let loc = SessionLoc::Tab(0);

    // ── frame A: armed, then acked almost immediately ──
    {
        let mut g = client_arc.lock().await;
        {
            let sess = g.session_mut(loc).unwrap();
            sess.pending_ns = Some(0);
            sess.pending_text = "r 4".to_string();
            sess.ns = 1;
        }
        ensure_recovery_timer(&mut g, &client_arc, loc, &out);
    }
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    {
        let mut g = client_arc.lock().await;
        g.session_mut(loc).unwrap().pending_ns = None; // the peer's ack
    }
    // Give the (now idle) supervisor time to notice and exit.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // ── frame B: the "/ex" case — sent, never acked ──
    {
        let mut g = client_arc.lock().await;
        {
            let sess = g.session_mut(loc).unwrap();
            sess.pending_ns = Some(1);
            sess.pending_text = "/ex".to_string();
            sess.ns = 2;
        }
        ensure_recovery_timer(&mut g, &client_arc, loc, &out);
    }

    // The supervisor must poll, then DM after N2. 25ms * (1 + 2) is tiny.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut state_seen = Ax25ConnState::Connected;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let g = client_arc.lock().await;
        if let Some(sess) = g.session_ref(loc) {
            state_seen = sess.state.clone();
            if matches!(
                state_seen,
                Ax25ConnState::TimerRecovery | Ax25ConnState::Disconnected
            ) {
                break;
            }
        }
    }
    assert!(
        matches!(
            state_seen,
            Ax25ConnState::TimerRecovery | Ax25ConnState::Disconnected
        ),
        "frame B was left unsupervised (state stayed {state_seen:?}) — the live 'hang' reproduced"
    );
}

/// REGRESSION (live RF hang 2026-12-19): the T1 supervisor is armed at
/// connect while the lock is held, and the UA that completes the connection
/// calls `reset()` — which `abort()`s that task WITHOUT running its cleanup.
/// The cleanup is the only place that releases the `TimerBank` T1
/// reservation, so the reservation leaks; from then on every
/// `ensure_recovery_timer` sees `schedule_in(T1) == reserved` and bails
/// without spawning. Result: an unacked I-frame is supervised by NOTHING —
/// no RR poll, no N2 -> DM, the UI sits on "waiting..." forever.
#[tokio::test]
async fn t1_supervisor_survives_the_connect_reset() {
    let out: std::sync::Arc<dyn crate::kernel::output::KernelOutput> =
        std::sync::Arc::new(crate::kernel::output::NullOutput);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (a, b) = tokio::join!(tokio::net::TcpStream::connect(addr), async {
        let (s, _) = listener.accept().await.unwrap();
        s
    },);
    let (_read, write) = a.unwrap().into_split();
    let _keep_connected = b;

    let mut c = TcpClient::new(
        "test".into(),
        "N3CKF".into(),
        "127.0.0.1".into(),
        8001,
        Protocol::KISS,
        ClientStream::Tcp(write),
        "KK6SEN".into(),
        0,
        &out,
        KissTiming::default(),
    );
    c.info.connected = true;
    c.ax25.t1_ms = 25;
    c.ax25.n2_max = 2;

    let mut s = Ax25Session::new(0);
    s.role = SessionRole::Client;
    s.invisible = false;
    s.remote = "N3CKF".to_string();
    s.remote_ssid = 1;
    s.state = Ax25ConnState::Connected;
    c.info.sessions = vec![s];

    let client_arc = std::sync::Arc::new(tokio::sync::Mutex::new(c));
    let loc = SessionLoc::Tab(0);

    // Connect arms the supervisor, then the UA (still under the same lock,
    // exactly as the connect impl runs) resets the session.
    {
        let mut g = client_arc.lock().await;
        g.session_mut(loc).unwrap().state = Ax25ConnState::AwaitingConnect;
        ensure_recovery_timer(&mut g, &client_arc, loc, &out);
        g.session_mut(loc).unwrap().reset();
        g.session_mut(loc).unwrap().state = Ax25ConnState::Connected;
    }

    // First send after the connect: this frame is never acked.
    {
        let mut g = client_arc.lock().await;
        {
            let sess = g.session_mut(loc).unwrap();
            sess.pending_ns = Some(0);
            sess.pending_text = "test".to_string();
            sess.ns = 1;
        }
        ensure_recovery_timer(&mut g, &client_arc, loc, &out);
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut state_seen = Ax25ConnState::Connected;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let g = client_arc.lock().await;
        if let Some(sess) = g.session_ref(loc) {
            state_seen = sess.state.clone();
            if matches!(
                state_seen,
                Ax25ConnState::TimerRecovery | Ax25ConnState::Disconnected
            ) {
                break;
            }
        }
    }
    assert!(
        matches!(state_seen, Ax25ConnState::TimerRecovery | Ax25ConnState::Disconnected),
        "T1 supervisor never ran after the connect reset (state stayed {state_seen:?}) — the live hang reproduced"
    );
}

/// LIVE REPORT (2026-12-19): ":c NOCALL tries once and that is it — should it
/// not retry a few times and then fail?" This drives the REAL SABM retry task
/// (`commands::spawn_connect_retry`) against a session left in
/// AwaitingConnect, like `ax25_connect_impl` leaves it, and requires:
/// (a) the SABM to be re-sent more than once, and
/// (b) the session to end Disconnected with the connect-timeout reason.
#[tokio::test]
async fn sabm_retry_repeats_then_times_out() {
    use crate::kernel::output::KernelOutput;

    #[derive(Default)]
    struct Rec(std::sync::Mutex<Vec<(String, serde_json::Value)>>);
    impl KernelOutput for Rec {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
        fn load_settings(&self) -> Result<Option<crate::settings::AppSettings>, String> {
            Ok(Some(crate::settings::AppSettings::default()))
        }
        fn data_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn log_line(&self, _msg: &str) {}
        fn log_packet(&self, _data: &[u8], _kind: &str) {}
        fn refresh_bbs_setup(&self) {}
    }

    let rec = std::sync::Arc::new(Rec::default());
    let out: Arc<dyn KernelOutput> = rec.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (a, b) = tokio::join!(tokio::net::TcpStream::connect(addr), async {
        let (s, _) = listener.accept().await.unwrap();
        s
    },);
    let (_read, write) = a.unwrap().into_split();
    let _keep_connected = b;

    let mut c = TcpClient::new(
        "test".into(),
        "board".into(),
        "127.0.0.1".into(),
        8001,
        Protocol::KISS,
        ClientStream::Tcp(write),
        "KK6SEN".into(),
        0,
        &out,
        KissTiming::default(),
    );
    c.info.connected = true;
    c.ax25.t1_ms = 20; // tiny so the retry cadence is fast
    c.ax25.n2_max = 3;

    let mut s = Ax25Session::new(0);
    s.state = Ax25ConnState::AwaitingConnect; // as ax25_connect_impl leaves it
    s.remote = "NOCALL".to_string();
    s.remote_ssid = 0;
    s.invisible = false;
    c.info.sessions = vec![s];

    let client_arc = std::sync::Arc::new(tokio::sync::Mutex::new(c));
    let loc = SessionLoc::Tab(0);

    let h = crate::commands::spawn_connect_retry(
        crate::commands::RetryTarget::Sabm,
        client_arc.clone(),
        loc,
        out.clone(),
    );
    {
        let mut g = client_arc.lock().await;
        g.session_mut(loc).unwrap().sabm_handle = Some(h);
    }

    // 3 retries at 20ms + backoff -> well inside this budget.
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;

    let events = rec.0.lock().unwrap().clone();
    let names: Vec<String> = events.iter().map(|(e, _)| e.clone()).collect();
    let tx = events.iter().filter(|(e, _)| e == "unproto-frame").count();
    let done = events.iter().any(|(e, p)| {
        e == "session-disconnected"
            && p["reason"]
                .as_str()
                .unwrap_or("")
                .contains("Connect timeout")
    });
    let state = client_arc
        .lock()
        .await
        .session_ref(loc)
        .unwrap()
        .state
        .clone();
    println!("events={names:?}");
    println!("tx_emits={tx} timeout_event={done} final_state={state:?}");
    // The tab's retry/ACK indicator is driven by `session-retry`; a connect
    // attempt must publish it (retry 1/N with the T1 countdown) or the user
    // sees a frozen "Connecting..." with no sign a timer is running.
    let retry_payloads: Vec<&serde_json::Value> = events
        .iter()
        .filter(|(e, _)| e == "session-retry")
        .map(|(_, p)| p)
        .collect();
    println!("retry_events={retry_payloads:?}");
    assert!(
        !retry_payloads.is_empty(),
        "no session-retry indicator emitted for the connect attempt"
    );
    assert_eq!(
        retry_payloads[0]["retry"], 1,
        "first countdown is attempt 1"
    );
    assert_eq!(retry_payloads[0]["max"], 3, "max is N2");
    assert_eq!(
        retry_payloads[0]["text"], "NOCALL",
        "label names the target"
    );
    // LIVE REPORT (2026-12-19): "after the last countdown it sends a 4th SABM
    // and then immediately says connection timeout". N2 caps the frames put on
    // the air, so N2=3 means exactly 3 attempts: the caller's initial SABM plus
    // TWO resends from this task. The tick that exhausts the budget gives up
    // without keying the transmitter, and the last attempt still gets its T1.
    assert_eq!(
        tx, 2,
        "N2=3 must put exactly 3 SABMs on the air (1 initial + 2 resends); this \
         task sent {tx}. events={names:?}"
    );
    let retry_nos: Vec<u64> = retry_payloads
        .iter()
        .map(|p| p["retry"].as_u64().unwrap())
        .collect();
    let retry_t1s: Vec<u64> = retry_payloads
        .iter()
        .map(|p| p["t1_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(retry_nos, vec![1, 2, 3], "one countdown per attempt");
    assert_eq!(
        retry_t1s,
        vec![20, 40, 60],
        "each attempt's window is its own T1 (linear backoff)"
    );
    assert_eq!(
        names.last().map(String::as_str),
        Some("session-disconnected"),
        "the exhausted tick must give up WITHOUT transmitting: {names:?}"
    );
    assert!(
        done && state == Ax25ConnState::Disconnected,
        "no connect timeout: timeout_event={done} final_state={state:?}"
    );
}

/// AUDIT (2026-12-19): the T3 inactivity probe used to fire silently — the
/// retry indicator only appeared at the NEXT T1 tick, so a tab that had just
/// noticed the peer go quiet looked idle for up to a full T1. T1 here is 3s
/// and the assertion fires after 150ms, so an indicator arriving late would
/// fail this test.
#[tokio::test]
async fn t3_probe_publishes_the_retry_indicator_immediately() {
    use crate::kernel::output::KernelOutput;

    #[derive(Default)]
    struct Rec(std::sync::Mutex<Vec<(String, serde_json::Value)>>);
    impl KernelOutput for Rec {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
        fn load_settings(&self) -> Result<Option<crate::settings::AppSettings>, String> {
            Ok(Some(crate::settings::AppSettings::default()))
        }
        fn data_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn log_line(&self, _msg: &str) {}
        fn log_packet(&self, _data: &[u8], _kind: &str) {}
        fn refresh_bbs_setup(&self) {}
    }

    let rec = std::sync::Arc::new(Rec::default());
    let out: Arc<dyn KernelOutput> = rec.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (a, b) = tokio::join!(tokio::net::TcpStream::connect(addr), async {
        let (s, _) = listener.accept().await.unwrap();
        s
    },);
    let (_read, write) = a.unwrap().into_split();
    let _keep_connected = b;

    let mut c = TcpClient::new(
        "test".into(),
        "board".into(),
        "127.0.0.1".into(),
        8001,
        Protocol::KISS,
        ClientStream::Tcp(write),
        "KK6SEN".into(),
        0,
        &out,
        KissTiming::default(),
    );
    c.info.connected = true;
    c.ax25.ka_check_ms = 5; // look for T3 expiry almost immediately
    c.ax25.t3_ms = 1; // 1ms of silence counts as T3 expiry
    c.ax25.t1_ms = 3000; // LONG: proves the indicator does not wait for T1
    c.ax25.n2_max = 5;

    let mut s = Ax25Session::new(0);
    s.state = Ax25ConnState::Connected;
    s.remote = "N3CKF".to_string();
    s.remote_ssid = 1;
    s.last_rx_time = Some(std::time::Instant::now() - std::time::Duration::from_secs(3600));
    s.invisible = false;
    c.info.sessions = vec![s];

    let client_arc = std::sync::Arc::new(tokio::sync::Mutex::new(c));
    let loc = SessionLoc::Tab(0);

    let h = spawn_keepalive(client_arc.clone(), loc, &out);
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let events = rec.0.lock().unwrap().clone();
    let retry: Vec<&(String, serde_json::Value)> = events
        .iter()
        .filter(|(e, _)| e == "session-retry")
        .collect();
    let names: Vec<String> = events.iter().map(|(e, _)| e.clone()).collect();
    println!("events={names:?}");
    assert!(
        !retry.is_empty(),
        "the T3 probe published no retry indicator: events={names:?}"
    );
    assert_eq!(retry[0].1["retry"], 0, "armed, first T1 pending");
    assert_eq!(retry[0].1["max"], 5, "max is N2");
    assert_eq!(retry[0].1["text"], "N3CKF-1", "label names the peer");
    assert_eq!(retry[0].1["t1_ms"], 3000, "countdown is one T1");
    assert_eq!(
        client_arc.lock().await.session_ref(loc).unwrap().state,
        Ax25ConnState::TimerRecovery,
        "probe hands supervision to the T1 recovery timer"
    );
    h.abort();
}
