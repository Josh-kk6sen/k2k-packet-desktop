// ─ K2K Packet Desktop — app display & send helpers ────────────
//
// Seam 3 (thin commands): pure display-formatting and AX.25 send-guard
// helpers moved out of the commands.rs god-file. These are self-contained
// and unit-testable with no Tauri/radio dependency — the first slice of
// decomposing commands.rs into thin delegates + a testable app layer.

use crate::agw;
use crate::kernel::{ax25, output::KernelOutput, session};
use serde_json::{json, Value};
use tokio::net::TcpStream;

/// How long a TCP dial to a TNC may take before it is reported as no answer.
///
/// Without this the OS SYN-retry budget applies (~2 minutes on Linux), which
/// blocks the auto-connect supervisor and leaves the UI on "Disconnected" with
/// no reason given. Five seconds matches the supervisor's retry cadence, so a
/// silent host costs one poll interval instead of two minutes.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Turn a TCP connect failure into a sentence a non-networking user can act on.
///
/// Always names the address and the protocol that was attempted, keeps the OS
/// detail at the end (support/debug), and never shows a bare "os error N" as the
/// whole message. Classification prefers `io::ErrorKind`; Windows WSA codes are
/// mapped explicitly because several of them arrive as `Other`.
pub fn tnc_connect_message(
    addr: &str,
    protocol: &str,
    kind: std::io::ErrorKind,
    code: Option<i32>,
    detail: &str,
) -> String {
    use std::io::ErrorKind;
    let tail = match code {
        Some(c) => format!("os error {c}"),
        None => detail.to_string(),
    };
    let lower = detail.to_lowercase();
    let looks_like_lookup =
        lower.contains("lookup") || lower.contains("name or service") || lower.contains("resolve");

    let msg = match kind {
        ErrorKind::ConnectionRefused => format!(
            "TNC not responding — nothing is listening at {addr} ({protocol}). Check the port (KISS 8001, AGWPE 8000) and that the TNC software is running."
        ),
        ErrorKind::TimedOut => format!(
            "No answer from {addr} ({protocol}) — the TNC may be off, on a different IP, or blocked by a firewall."
        ),
        ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => format!(
            "This computer can't reach {addr} ({protocol}) — check the network connection and that the IP address is right."
        ),
        ErrorKind::PermissionDenied => format!(
            "The system blocked the connection to {addr} ({protocol}) — a firewall or security program is stopping it."
        ),
        ErrorKind::AddrNotAvailable => format!(
            "The address {addr} isn't available on this computer ({protocol}) — check the TNC's IP."
        ),
        ErrorKind::InvalidInput => format!(
            "{addr} isn't a usable address for {protocol} — check the Host and Port fields."
        ),
        _ if looks_like_lookup => format!(
            "“{addr}” isn't an address this computer can look up — enter the TNC's IP directly, e.g. 192.168.1.20."
        ),
        // Windows WSA codes that land in Other.
        _ => match code {
            Some(10061) => format!(
                "TNC not responding — nothing is listening at {addr} ({protocol}). Check the port (KISS 8001, AGWPE 8000) and that the TNC software is running."
            ),
            Some(10060) => format!(
                "No answer from {addr} ({protocol}) — the TNC may be off, on a different IP, or blocked by a firewall."
            ),
            Some(10065) | Some(10051) => format!(
                "This computer can't reach {addr} ({protocol}) — check the network connection and that the IP address is right."
            ),
            Some(10013) => format!(
                "The system blocked the connection to {addr} ({protocol}) — a firewall or security program is stopping it."
            ),
            Some(11001) => format!(
                "“{addr}” isn't an address this computer can look up — enter the TNC's IP directly, e.g. 192.168.1.20."
            ),
            _ => format!("Could not connect to the TNC at {addr} ({protocol})."),
        },
    };
    format!("{msg} ({tail})")
}

/// Open a TCP transport to a TNC and configure TCP keepalive, returning the
/// split reader/writer halves. Shared by the kiss_connect / agw_connect
/// commands (which then load their own timing and build the client).
pub async fn open_tcp_io(
    addr: &str,
    protocol: &str,
) -> Result<
    (
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
    ),
    String,
> {
    // The dial must not inherit the OS SYN-retry budget: a blackholed host
    // (wrong IP, firewall dropping packets, TNC powered off behind a switch)
    // leaves `connect` hanging for ~2 minutes, and the auto-connect supervisor
    // cannot re-try until it returns — the UI sits on "Disconnected" with no
    // explanation. Bound it to the same order as the retry cadence instead.
    let stream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(r) => r.map_err(|e| {
            tnc_connect_message(addr, protocol, e.kind(), e.raw_os_error(), &e.to_string())
        })?,
        Err(_) => {
            return Err(format!(
                "No answer from {addr} ({protocol}) within {} s — the TNC may be off, on a \
                 different IP, or blocked by a firewall.",
                CONNECT_TIMEOUT.as_secs()
            ))
        }
    };
    // Configure TCP keepalive so dead links are detected in ~25 seconds
    // instead of the OS default of 2 hours.
    session::configure_keepalive(&stream);
    Ok(stream.into_split())
}

/// Open a TCP transport and load the KISS timing settings from disk.
/// Returns (reader, writer, timing). Used by the kiss_connect command.
pub async fn open_tcp_stream(
    addr: &str,
    out: &dyn KernelOutput,
) -> Result<
    (
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
        session::KissTiming,
    ),
    String,
> {
    let (reader, writer) = open_tcp_io(addr, "KISS").await?;
    // Load timing + TNC parameter settings from disk
    let timing = session::KissTiming::from_settings_or_default(out);
    Ok((reader, writer, timing))
}

/// Build the linpac-style radio header line for a sent frame:
/// `"radio: fm SRC to DST [via ... ]ctl LABEL [pid] len N"`.
/// Pass `pid: ""` for control frames that carry no PID byte.
pub fn format_radio_header(
    src: &str,
    dest: &str,
    via: &str,
    ctl: &str,
    pid: &str,
    len: usize,
) -> String {
    if pid.is_empty() {
        format!(
            "radio: fm {} to {} {}ctl {} len {}",
            src, dest, via, ctl, len
        )
    } else {
        format!(
            "radio: fm {} to {} {}ctl {} {} len {}",
            src, dest, via, ctl, pid, len
        )
    }
}

#[allow(clippy::too_many_arguments)]
/// Emit a frame we just sent to the unproto monitor panel: builds the
/// radio header, raw-KISS hex, and "SRC>DST: body" line, then fires the
/// event with sent=true. `body` is the payload text ("" for control
/// frames, which render as "[CTL]" in the panel).
pub fn emit_sent_frame(
    app_handle: &dyn crate::kernel::output::KernelOutput,
    my_call: &str,
    my_ssid: u8,
    remote: &str,
    remote_ssid: u8,
    digis: &[String],
    ctl_label: &str,
    pid_label: &str,
    body: &str,
    frame_type: &str,
    len: usize,
    frame_bytes: &[u8],
) {
    let src_label = ax25::fmt_call(my_call, my_ssid);
    let dest_label = ax25::fmt_call(remote, remote_ssid);
    let via_part = ax25::format_via(digis);
    let radio_header = format_radio_header(
        &src_label,
        &dest_label,
        &via_part,
        ctl_label,
        pid_label,
        len,
    );
    let raw_kiss = ax25::fmt_raw_kiss(frame_bytes);
    let formatted = if body.is_empty() {
        format!("{}>{}: [{}]", src_label, dest_label, ctl_label)
    } else {
        format!("{}>{}: {}", src_label, dest_label, body)
    };
    crate::session::emit_unproto_frame(
        app_handle,
        &src_label,
        &dest_label,
        body,
        &formatted,
        frame_type,
        digis,
        &radio_header,
        &raw_kiss,
        true,
    );
}

/// Apply the send guards and pull the state an I-frame needs: the session
/// must be Connected or TimerRecovery, the remote not RNR-busy, and the
/// window=1 slot free (no unacked frame in flight).
pub fn session_send_state(
    session: &mut session::Ax25Session,
    app_handle: &dyn crate::kernel::output::KernelOutput,
) -> Result<(String, u8, Vec<String>, u8, u8), String> {
    // Kernel allows transmission in state 3 (Connected) and state 4
    // (Timer Recovery) — block everywhere else.
    if session.state != session::Ax25ConnState::Connected
        && session.state != session::Ax25ConnState::TimerRecovery
    {
        return Err("Not connected".to_string());
    }
    // Check if remote is busy (RNR received)
    if session.remote_busy {
        app_handle.emit(
            "system-message",
            serde_json::json!({
                "text": "Remote is busy (RNR) — waiting..."
            }),
        );
        return Err("Remote busy".to_string());
    }
    // Window=1 guard: only one outstanding I-frame is tracked. A second
    // send while pending would reuse N(S) (after a REJ reset) and the
    // retransmit would carry the wrong text. Kernel queues (window=2);
    // we block instead to avoid silent data loss.
    if session.pending_ns.is_some() {
        app_handle.emit(
            "system-message",
            serde_json::json!({
                "text": "Previous frame not yet acknowledged — waiting..."
            }),
        );
        return Err("Frame in flight".to_string());
    }
    Ok((
        session.remote.clone(),
        session.remote_ssid,
        session.digis.clone(),
        session.ns,
        session.nr,
    ))
}

/// Advance N(S) and record the frame just sent as pending for
/// retransmission. Only the oldest unacknowledged frame is tracked — if
/// one is already pending we don't overwrite it; the retry task resends
/// the oldest and the remote's N(R) ACKs everything up to that point
/// (AX.25 modulo-8 sequencing).
pub fn store_pending_iframe(session: &mut session::Ax25Session, text: &str, sent_ns: u8) {
    session.ns = (session.ns + 1) & 0x07;
    if session.pending_ns.is_none() {
        session.pending_text = text.to_string();
        session.pending_ns = Some(sent_ns);
    }
    session.last_send_time = Some(std::time::Instant::now());
}

/// Frame-type fallback when the verbose header is absent: pull the
/// "ctl <TYPE>" token out of the AGW frame's first line.
pub fn fallback_frame_type(frame: &agw::AgwFrame) -> String {
    let agw_header = String::from_utf8_lossy(&frame.data);
    let fl = agw_header.lines().next().unwrap_or("");
    if let Some(ctl_pos) = fl.find("ctl ") {
        let rest = &fl[ctl_pos + 4..];
        rest.split_whitespace().next().unwrap_or("S").to_uppercase()
    } else {
        "S".to_string()
    }
}

// ── AGW monitor / verbose-line parsing (pure) ─────────────
/// Strip the AGWPE line-number prefix: "1:Fm ..." → "Fm ...".
/// Returns the trimmed line unchanged when there is no such prefix.
pub fn strip_agw_line_prefix(line: &str) -> &str {
    let trimmed = line.trim();
    if let Some(colon) = trimmed.find(':') {
        if colon > 0
            && colon <= 3
            && trimmed[..colon].chars().all(|c| c.is_ascii_digit())
            && trimmed[colon + 1..].trim_start().starts_with("Fm ")
        {
            trimmed[colon + 1..].trim_start()
        } else {
            trimmed
        }
    } else {
        trimmed
    }
}

/// Parse the digipeater path from a verbose line: "Fm CALL To DEST Via CALL1,... <UI ...>".
/// Returns "via CALL1 CALL2" or "" when there is no via section.
pub fn parse_verbose_via(clean_first: &str) -> String {
    if let Some(via_start) = clean_first.find(" Via ") {
        let after = &clean_first[via_start + 5..];
        if let Some(end) = after.find(" <") {
            format!("via {}", &after[..end])
        } else if let Some(end) = after.find(" [") {
            format!("via {}", &after[..end])
        } else {
            String::new()
        }
    } else {
        String::new()
    }
}

/// Parse the PID token from a verbose line: "pid=xx" → "XX".
pub fn parse_verbose_pid(clean_first: &str) -> String {
    if let Some(pid_start) = clean_first.find("pid=") {
        let after = &clean_first[pid_start + 4..];
        after
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .unwrap_or("")
            .to_uppercase()
    } else {
        String::new()
    }
}

/// Verbose frame type, full form: folds the P/F token (and I-frame N(S)/N(R))
/// into the display label like the KISS path — "UI+" / "UI-" / "I00+".
/// Direwolf format: "<UI pid=F0 Len=4 P=1 >" / "<I S0 R0 pid=F0 Len=4 P=1 >".
pub fn parse_verbose_frame_type(clean_first: &str) -> String {
    if let Some(lt_start) = clean_first.find(" <") {
        let after = &clean_first[lt_start + 2..];
        let toks: Vec<&str> = after.split_whitespace().collect();
        let t = toks.first().copied().unwrap_or("");
        if !t.is_empty() && t.chars().all(|c| c.is_ascii_uppercase()) {
            let mut ft = t.to_string();
            if ft == "I" {
                // I-frame: "<I S0 R0 pid=... P=1 >" → "I00+"
                let mut ns = String::new();
                let mut nr = String::new();
                for tok in toks.iter().skip(1) {
                    if let Some(v) = tok.strip_prefix('S') {
                        ns = v.to_string();
                    } else if let Some(v) = tok.strip_prefix('R') {
                        nr = v.to_string();
                    } else if let Some(v) =
                        tok.strip_prefix("P=").or_else(|| tok.strip_prefix("F="))
                    {
                        ft = format!("I{}{}{}", ns, nr, if v == "1" { "+" } else { "-" });
                        break;
                    }
                }
            } else {
                for tok in toks.iter().skip(1) {
                    if let Some(v) = tok.strip_prefix("P=").or_else(|| tok.strip_prefix("F=")) {
                        ft.push_str(if v == "1" { "+" } else { "-" });
                        break;
                    }
                }
            }
            ft
        } else {
            String::new()
        }
    } else {
        String::new()
    }
}

/// Split AGWPE monitor data after its verbose header line: first after the
/// "Fm ..." line, else after the first newline. Returns None when the data
/// contains no newline at all (caller applies its own fallback).
pub fn split_after_verbose_header(data: &[u8]) -> Option<Vec<u8>> {
    // Strategy 1: Find "Fm" in the data and find the first \n or \r after it
    let after_fm = data.windows(3).position(|w| w == b"Fm ");
    let split_pos = after_fm.and_then(|fm_pos| {
        // Start searching for newline after the end of "Fm ..." line
        let search_start = fm_pos + 3;
        data[search_start..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
            .map(|p| search_start + p)
    });
    // Fallback: first newline (may include verbose header if no Fm found)
    let pos = split_pos.or_else(|| data.iter().position(|&b| b == b'\n' || b == b'\r'))?;
    let mut start = pos + 1;
    // Skip \n after \r (CRLF)
    if start < data.len() && data[start] == b'\n' {
        start += 1;
    }
    Some(
        data[start..]
            .iter()
            .take_while(|&&b| b != 0)
            .copied()
            .collect(),
    )
}

/// Map the verbose PID token back to a byte; falls back to the AGW header
/// PID when the verbose line carried no pid= token.
pub fn actual_pid(verbose_pid: &str, header_pid: u8) -> u8 {
    if verbose_pid == "F0" {
        0xF0
    } else if verbose_pid == "CF" {
        0xCF
    } else {
        header_pid
    }
}

/// Build the display triple for a monitored/own payload: NET/ROM gets its
/// decoded text (or a hex dump), text PID gets "(Text)" labeling, anything
/// else shows the raw hex PID. `payload` feeds NET/ROM parsing (raw bytes —
/// the monitor arm keeps these unstripped), `display` is what the text
/// branches render (the monitor arm strips line-number prefixes here).
pub fn format_monitor_payload(
    payload: &[u8],
    display: &[u8],
    actual_pid_byte: u8,
    fallback_ft: &str,
) -> (String, String, String) {
    // NET/ROM is identified by its PID alone. The old `payload[0] == 0xFF`
    // sniff pulled non-NET/ROM payloads into this branch and relabelled them
    // "CF(NET/ROM)", hiding the PID the frame actually carried.
    let is_netrom = actual_pid_byte == 0xCF;
    if is_netrom {
        if let Some((netrom_display, _suffix)) = crate::netrom::parse_netrom_frame(payload) {
            (
                netrom_display,
                "CF(NET/ROM)".to_string(),
                "NET/ROM".to_string(),
            )
        } else {
            let hex: String = ax25::fmt_raw_kiss(payload);
            (
                format!("[NET/ROM] {}", hex),
                "CF(NET/ROM)".to_string(),
                "NET/ROM".to_string(),
            )
        }
    } else if actual_pid_byte == 0xF0 {
        (
            String::from_utf8_lossy(display).trim().to_string(),
            "F0(Text)".to_string(),
            fallback_ft.to_string(),
        )
    } else {
        (
            String::from_utf8_lossy(display).trim().to_string(),
            format!("{:02X}", actual_pid_byte),
            fallback_ft.to_string(),
        )
    }
}

/// Radio header line for AGW monitor echoes (via optional).
pub fn agw_radio_header(
    src_label: &str,
    dst_label: &str,
    via: &str,
    frame_type: &str,
    pid_label: &str,
    len: usize,
) -> String {
    if via.is_empty() {
        format!(
            "radio: {} to {} ctl {} pid={} len {}",
            src_label, dst_label, frame_type, pid_label, len
        )
    } else {
        format!(
            "radio: {} to {} {} ctl {} pid={} len {}",
            src_label, dst_label, via, frame_type, pid_label, len
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_via_empty_for_direct_path() {
        assert_eq!(ax25::format_via(&[]), "");
    }

    #[test]
    fn format_via_upperand_spaced() {
        let digis = vec!["kjohn".to_string(), "KBANN".to_string()];
        assert_eq!(ax25::format_via(&digis), "via KJOHN KBANN ");
    }

    #[test]
    fn radio_header_no_pid_for_control() {
        let h = format_radio_header("KK6SEN-0", "COOL", "via KBANN ", "SABM", "", 0);
        assert_eq!(h, "radio: fm KK6SEN-0 to COOL via KBANN ctl SABM len 0");
    }

    #[test]
    fn radio_header_with_pid() {
        let h = format_radio_header("KK6SEN-0", "COOL", "", "I", "F0", 5);
        assert_eq!(h, "radio: fm KK6SEN-0 to COOL ctl I F0 len 5");
    }

    #[test]
    fn session_send_state_rejects_awaiting_connect() {
        let mut s = session::Ax25Session::new(0);
        s.state = session::Ax25ConnState::AwaitingConnect;
        assert_eq!(
            session_send_state(&mut s, &crate::kernel::output::NullOutput),
            Err("Not connected".to_string())
        );
    }

    #[test]
    fn store_pending_advances_ns_only_first() {
        let mut s = session::Ax25Session::new(0);
        store_pending_iframe(&mut s, "hello", 0);
        assert_eq!(s.ns, 1);
        assert_eq!(s.pending_ns, Some(0));
        store_pending_iframe(&mut s, "second", 1);
        assert_eq!(s.ns, 2);
        // oldest kept
        assert_eq!(s.pending_ns, Some(0));
        assert_eq!(s.pending_text, "hello");
    }

    #[test]
    fn strip_agw_line_prefix_removes_line_number() {
        assert_eq!(
            strip_agw_line_prefix("1:Fm COOL To KK6SEN <I> nope"),
            "Fm COOL To KK6SEN <I> nope"
        );
        assert_eq!(
            strip_agw_line_prefix("Fm COOL no prefix"),
            "Fm COOL no prefix"
        );
    }

    #[test]
    fn parse_verbose_via_extracts_path() {
        let l = "Fm COOL To KK6SEN Via KBANN,KJOHN <UI pid=F0 Len=4 P=1 >";
        assert_eq!(parse_verbose_via(l), "via KBANN,KJOHN");
        // no via
        let direct = "Fm COOL To KK6SEN <UI pid=F0 Len=4 >";
        assert_eq!(parse_verbose_via(direct), "");
    }

    #[test]
    fn parse_verbose_frame_type_folds_ui_pbit() {
        let l = "Fm COOL To KK6SEN <UI pid=F0 Len=4 P=1 >";
        assert_eq!(parse_verbose_frame_type(l), "UI+");
        // no frame token -> empty
        assert_eq!(parse_verbose_frame_type("Fm COOL To KK6SEN"), "");
    }

    #[test]
    fn actual_pid_maps_text_and_cf() {
        assert_eq!(actual_pid("F0", 0x00), 0xF0);
        assert_eq!(actual_pid("CF", 0x00), 0xCF);
        // fallback to header pid when verbose pid unknown
        assert_eq!(actual_pid("xx", 0xAA), 0xAA);
    }

    #[test]
    fn agw_radio_header_no_via_and_with_via() {
        assert_eq!(
            agw_radio_header("KK6SEN-0", "COOL", "", "UI", "F0(Text)", 4),
            "radio: KK6SEN-0 to COOL ctl UI pid=F0(Text) len 4"
        );
        assert_eq!(
            agw_radio_header("KK6SEN-0", "COOL", "via KBANN", "I", "F0", 3),
            "radio: KK6SEN-0 to COOL via KBANN ctl I pid=F0 len 3"
        );
    }

    // ── NET/ROM classification (AGWPE / monitor arm) ──────────────────────
    //
    // NET/ROM is PID 0xCF and nothing else. A payload that merely starts with
    // 0xFF used to be drafted into the NET/ROM branch and relabelled
    // "CF(NET/ROM)", hiding the PID the frame really carried.

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|t| u8::from_str_radix(t, 16).unwrap())
            .collect()
    }

    /// Real capture: K6BER-5's NODES broadcast (0xFF + name + 6 × 21-byte routes).
    const BCAST: &str = "ff 42 45 52 52 59 20 9c 6c 84 a6 a6 40 08 23 44 49 47 49 20 9c 6c 84 \
                         a6 a6 40 08 46 96 92 6c b4 90 88 0a 53 43 4c 41 52 41 96 92 6c b4 90 88 0a 46";

    /// Real capture: NET/ROM L3 data — the frame that used to print a fake
    /// routing table (a 0xFF-leading payload is only *coincidentally* absent
    /// here; the old sniff also mislabelled non-0xCF payloads).
    const L3_DATA: &str = "96 8c 6c 82 9c b0 08 96 6c 8c 84 40 40 0b 19 01 18 00 01 05 4a 4f 48 \
                           4e 3a 4b 46 36 41 4e 58 2d 34 7d 20 43 6f 6e 6e 65 63 74 65 64 20 74 6f \
                           20 4a 42 4f 58 0d";

    #[test]
    fn text_pid_with_ff_payload_stays_text() {
        // A 0xFF-leading payload under a text PID must keep its own label —
        // this is exactly what the removed `payload[0] == 0xFF` sniff broke.
        let payload = hex(BCAST);
        let (display, pid_label, frame_type) =
            format_monitor_payload(&payload, &payload, 0xF0, "UI");
        assert_eq!(pid_label, "F0(Text)");
        assert_eq!(frame_type, "UI");
        assert!(!display.contains("NET/ROM"), "{display}");
    }

    #[test]
    fn netrom_pid_decodes_routing_broadcast() {
        let payload = hex(BCAST);
        let (display, pid_label, frame_type) =
            format_monitor_payload(&payload, &payload, 0xCF, "UI");
        assert_eq!(pid_label, "CF(NET/ROM)");
        assert_eq!(frame_type, "NET/ROM");
        assert!(display.starts_with("NET/ROM Routing: BERRY"), "{display}");
        assert!(display.contains("N6BSS-4"), "{display}");
    }

    #[test]
    fn netrom_pid_decodes_l3_data_not_routing() {
        let payload = hex(L3_DATA);
        let (display, pid_label, _) = format_monitor_payload(&payload, &payload, 0xCF, "I");
        assert_eq!(pid_label, "CF(NET/ROM)");
        assert!(
            display.starts_with("NET/ROM data: KF6ANX-4 -> K6FB-5"),
            "{display}"
        );
        assert!(!display.contains("Routing"), "{display}");
    }

    #[test]
    fn netrom_pid_with_unknown_shape_falls_back_to_hex() {
        // Correct PID, bytes that are not a NET/ROM header: keep the label,
        // dump hex, and do not invent a decode.
        let payload =
            hex("de ad be ef de ad be ef de ad be ef de ad be ef de ad be ef de ad be ef");
        let (display, pid_label, _) = format_monitor_payload(&payload, &payload, 0xCF, "UI");
        assert_eq!(pid_label, "CF(NET/ROM)");
        assert!(display.starts_with("[NET/ROM] "), "{display}");
    }
}
#[cfg(test)]
mod tnc_error_message_tests {
    use super::tnc_connect_message;
    use std::io::ErrorKind;

    /// Every failure must name the address AND the protocol the user selected —
    /// the old text was "Connection failed: Connection refused (os error 111)"
    /// with no idea what it tried to reach.
    #[test]
    fn refused_message_names_address_protocol_and_port_hint() {
        let m = tnc_connect_message(
            "192.168.1.20:8001",
            "KISS",
            ErrorKind::ConnectionRefused,
            Some(111),
            "Connection refused (os error 111)",
        );
        assert!(m.contains("192.168.1.20:8001"), "{m}");
        assert!(m.contains("KISS"), "{m}");
        assert!(m.contains("8001") && m.contains("8000"), "port hint: {m}");
        assert!(
            m.ends_with("(os error 111)"),
            "detail kept for support: {m}"
        );
        assert!(!m.starts_with("Connection failed"), "{m}");
    }

    #[test]
    fn timeout_message_suggests_causes() {
        let m = tnc_connect_message("10.0.0.5:8000", "AGWPE", ErrorKind::TimedOut, Some(110), "");
        assert!(m.starts_with("No answer from 10.0.0.5:8000 (AGWPE)"), "{m}");
        assert!(m.contains("firewall"), "{m}");
    }

    #[test]
    fn windows_codes_are_mapped_even_when_kind_is_other() {
        let m = tnc_connect_message(
            "192.168.1.20:8001",
            "KISS",
            ErrorKind::Other,
            Some(10061),
            "",
        );
        assert!(m.contains("nothing is listening"), "{m}");
        let t = tnc_connect_message(
            "192.168.1.20:8001",
            "KISS",
            ErrorKind::Other,
            Some(10060),
            "",
        );
        assert!(t.starts_with("No answer from"), "{t}");
    }

    #[test]
    fn unresolvable_host_is_explained_without_os_jargon_only() {
        let m = tnc_connect_message(
            "tnc.local:8001",
            "KISS",
            ErrorKind::Other,
            None,
            "failed to lookup address information: Name or service not known",
        );
        assert!(
            m.contains("isn't an address this computer can look up"),
            "{m}"
        );
        assert!(m.contains("192.168.1.20"), "gives an example IP: {m}");
    }

    #[test]
    fn unknown_failure_still_contextualised() {
        let m = tnc_connect_message(
            "1.2.3.4:9999",
            "AGWPE",
            ErrorKind::Other,
            Some(4242),
            "weird",
        );
        assert!(
            m.contains("Could not connect to the TNC at 1.2.3.4:9999 (AGWPE)"),
            "{m}"
        );
        assert!(m.contains("os error 4242"), "{m}");
    }
}

/// Live connection list, shaped exactly as both front-ends consume it.
///
/// Shared by the browser `/api/state` endpoint and the `connection_snapshot`
/// command, so the desktop page and a browser tab see identical status
/// without re-implementing the shape.
pub async fn connections_json(state: &crate::session::AppState) -> serde_json::Value {
    let core = state.core.lock().await;
    let mut list = Vec::new();
    for arc in &core.connections {
        // Lock (don't try_lock): a connection that happens to be busy is still
        // part of the state, and a snapshot that silently omits it looks like
        // "not connected" in a newly opened tab.
        {
            let c = arc.lock().await;
            let tabs: Vec<Value> = c
                .info
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| s.state != crate::session::Ax25ConnState::Disconnected)
                .map(|(i, s)| {
                    json!({
                        "tab": i,
                        "state": format!("{:?}", s.state),
                        "remote": s.remote,
                        "remoteSsid": s.remote_ssid,
                    })
                })
                .collect();
            list.push(json!({
                "id": c.info.id,
                "label": c.info.label,
                "host": c.info.host,
                "port": c.info.port,
                "connected": c.info.connected,
                "protocol": match c.protocol {
                    crate::session::Protocol::KISS => "KISS",
                    crate::session::Protocol::AGW => "AGW",
                    crate::session::Protocol::SERIAL => "SERIAL",
                    crate::session::Protocol::OPEN_TNC => "OPEN_TNC",
                },
                "tabs": tabs,
            }));
        }
    }
    json!(list)
}
