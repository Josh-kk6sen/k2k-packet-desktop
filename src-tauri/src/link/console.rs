// ─ TNC command console ─
//
// KISS is a byte pipe: a TNC in KISS mode ignores every ASCII command, so
// "change a setting" means leaving KISS, talking to the command prompt, and
// going back (or not). This module owns that whole mode, one session at a time:
//
//   open   → serial::KISS_EXIT, wait for `cmd:`, hand back the banner text
//   stream → a background reader pushes whatever the TNC says, as it says it
//   write  → raw bytes, exactly as typed
//   close  → optionally `INTFACE KISS` + `RESET`, then drop the port
//
// The console is a TERMINAL, not a request/response API and not a line-oriented
// command runner. Two consequences shape this module:
//
//   * One task owns the read half and emits `tnc-console-data` as bytes arrive.
//     Reading the reply inside a send meant everything asynchronous — `***
//     CONNECTED` after a `C` (the far end answers one FRACK later), monitor
//     lines, beacons, incoming text, the mailbox's `(BBS)>` prompt — sat in the
//     tty buffer until the user typed something else.
//   * The write side is RAW. The unit runs `ECHO ON`, so every keystroke comes
//     back and the pane is driven by that echo, exactly like picocom. A line is
//     never buffered here and no CR is appended: once connected, what you type
//     is packet payload, and the TNC's own line editing ($08/$18/$12) only
//     works if it sees the bytes as typed.
//
// The port stays open between calls, which is why the session lives in a global
// slot rather than being re-opened per command (a re-open would reset the TNC's
// command state and lose the prompt). It is deliberately exclusive: the app
// refuses a KISS connection to the same device while the console is open, and
// the console refuses to open while a KISS connection owns the device — two
// readers on one tty silently steal each other's bytes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;

use super::serial::{self, SerialConfig, SerialReader, SerialWriter};
use crate::kernel::output::KernelOutput;

struct Session {
    path: String,
    writer: SerialWriter,
    /// Shared with the reader task. `close()` stops the task before touching it.
    reader: Arc<Mutex<SerialReader>>,
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

fn slot() -> &'static Mutex<Option<Session>> {
    static SLOT: OnceLock<Mutex<Option<Session>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Device path if a console session is open.
pub async fn status() -> Option<String> {
    slot().lock().await.as_ref().map(|s| s.path.clone())
}

/// Decide whether one line of TNC output is worth showing, and return it
/// stripped of wire noise.
///
/// Used for the OPEN banner only. In terminal mode the unit echoes the
/// KISS-exit bytes we write first: 0xC0 comes back as `$` and the trailing
/// 0xFF 0xC0 draws `EH?`. Neither is information. Only a *trailing* run of `$`
/// is an artifact — `DISP` prints real values like `CANLINE  $18`, which must
/// survive untouched.
fn clean_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '$') {
        return None;
    }
    let mut line = line.to_string();
    let end = line.trim_end();
    let no_dollar = end.trim_end_matches('$');
    // Any trailing run is an artifact — including a single one glued to the
    // prompt (`cmd:$`), which an off-by-one used to keep.
    if no_dollar.len() != end.len() && !no_dollar.trim().is_empty() {
        line = no_dollar.trim_end().to_string();
    }
    if line.trim().is_empty() {
        return None;
    }
    Some(line)
}

/// Drop control bytes AND the U+FFFD that `from_utf8_lossy` substitutes for
/// binary: the KISS-exit bytes echo back as 0xC0 0xFF 0xC0, which is not text
/// and must not reach the pane as replacement characters.
fn is_printable(c: char) -> bool {
    c == '\r' || c == '\n' || (c >= ' ' && c != '\u{7f}' && c != '\u{fffd}')
}

fn clean(raw: &[u8], drop_artifacts: bool) -> String {
    let text = String::from_utf8_lossy(raw);
    let printable: String = text.chars().filter(|c| is_printable(*c)).collect();
    let mut kept: Vec<String> = Vec::new();
    for line in printable.split(['\r', '\n']) {
        let Some(line) = clean_line(line) else {
            continue;
        };
        if drop_artifacts && line.trim() == "EH?" {
            continue;
        }
        // The open loop sends several CRs, so the unit answers each with a
        // fresh `cmd:` — the pane must not show a column of them.
        if line.trim() == "cmd:" && kept.last().map(|p: &String| p.trim()) == Some("cmd:") {
            continue;
        }
        kept.push(line);
    }
    kept.join("\r\n")
}

/// Streaming sanitiser for a live terminal.
///
/// The console renders the byte stream as it arrives — including a partial
/// line — because the unit echoes every keystroke and a line-buffered reader
/// would keep typing invisible until Enter. Keep exactly what a terminal draws
/// (printable text, CR, LF, TAB, backspace) and drop the rest, notably the
/// U+FFFD that `from_utf8_lossy` makes of the KISS-exit bytes the unit echoes
/// back. Real `$`-prefixed values (`CANLINE  $18`) are printable and survive.
fn sanitize_stream(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .chars()
        .filter(|c| {
            matches!(*c, '\r' | '\n' | '\t' | '\u{8}')
                || (*c >= ' ' && *c != '\u{7f}' && *c != '\u{fffd}')
        })
        .collect()
}

fn spawn_reader(
    reader: Arc<Mutex<SerialReader>>,
    stop: Arc<AtomicBool>,
    out: crate::app::Out,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let chunk = {
                let mut guard = reader.lock().await;
                serial::read_for(&mut guard, Duration::from_millis(120)).await
            };
            if chunk.is_empty() {
                continue;
            }
            let text = sanitize_stream(&chunk);
            if !text.is_empty() {
                out.emit("tnc-console-data", serde_json::json!({ "text": text }));
            }
        }
    })
}

/// Take the port and put the TNC at its command prompt. Returns everything the
/// TNC said while getting there (banner, echoed CRs, `cmd:`) so the user sees a
/// real terminal rather than a blank window; from then on the reader task
/// streams whatever arrives.
pub async fn open_path(path: &str, baud: u32, out: crate::app::Out) -> Result<String, String> {
    let mut slot = slot().lock().await;
    if let Some(s) = slot.as_ref() {
        return Err(format!(
            "TNC console is already open on {} — close it first",
            s.path
        ));
    }

    let (mut writer, mut reader) = serial::open(&SerialConfig {
        path: path.to_string(),
        baud,
    })?;

    // Leave KISS (harmless noise if the TNC is already in terminal mode).
    // Padded with extra C0s: a single C0 FF C0 can be swallowed when the TNC's
    // KISS parser is mid-frame, and then the unit answers nothing at all.
    writer
        .try_send_blocking(serial::KISS_EXIT)
        .map_err(|e| format!("Could not send KISS exit: {e}"))?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let mut seen = Vec::new();
    let mut at_prompt = false;
    for round in 0..12 {
        // Nothing after a few tries: the exit frame can be swallowed when the
        // TNC's KISS parser had a partial frame buffered. Send it again before
        // reporting a dead port.
        if round == 4 && seen.is_empty() {
            let _ = writer.try_send_blocking(serial::KISS_EXIT);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        writer
            .try_send_blocking(b"\r")
            .map_err(|e| format!("Could not send CR: {e}"))?;
        let chunk = serial::read_for(&mut reader, Duration::from_millis(350)).await;
        if chunk.is_empty() && !seen.is_empty() {
            break;
        }
        seen.extend_from_slice(&chunk);
        if serial::contains(&seen, b"cmd:") {
            at_prompt = true;
            break;
        }
    }

    if !at_prompt {
        // Dropping writer/reader here closes the port again.
        return Err(format!(
            "TNC did not answer at the command prompt on {path} at {baud} baud. \
             Check the baud rate (ABAUD), that the TNC is powered, and that no other \
             program (picocom, minicom, another app) holds the port. Heard: {}",
            serial::clip(&seen)
        ));
    }

    // The unit echoes our KISS-exit bytes as a trailing `$` (and `EH?`) AFTER
    // the prompt, so the raw reader would otherwise start on that noise. Drain
    // it into the banner, where `clean` strips it.
    let extra = serial::read_for(&mut reader, Duration::from_millis(200)).await;
    seen.extend_from_slice(&extra);

    // Collapse repeated prompts: the wait loop sends several CRs, so the banner
    // can arrive with more than one `cmd:` in the same read.
    let mut text = clean(&seen, true);
    // The banner only appears when the unit actually leaves KISS. Opening the
    // console on a TNC that is already at its prompt (the normal case now that
    // closing leaves it there) yields no banner — say so instead of showing an
    // empty pane.
    if !text.to_ascii_uppercase().contains("KANTRONICS") {
        text = format!(
            "TNC answered at its command prompt (no banner: it was already out of KISS).\r\n{text}"
        );
    }

    let reader = Arc::new(Mutex::new(reader));
    let stop = Arc::new(AtomicBool::new(false));
    let task = spawn_reader(reader.clone(), stop.clone(), out);
    *slot = Some(Session {
        path: path.to_string(),
        writer,
        reader,
        stop,
        task,
    });
    Ok(text)
}

/// Send one command line. Kept for the web API and any caller that wants a
/// whole line at once; the UI writes raw bytes instead (see `write_raw_str`).
/// Write-only: the TNC's answer arrives on the `tnc-console-data` stream.
///
/// An empty line sends a bare CR — that is how a terminal asks a node for its
/// prompt, and it was previously swallowed as "nothing to do".
pub async fn send_line(line: &str) -> Result<String, String> {
    let mut slot = slot().lock().await;
    let session = slot
        .as_mut()
        .ok_or_else(|| "TNC console is not open".to_string())?;

    let text = line.trim_end_matches(['\r', '\n']);
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(b'\r');
    session
        .writer
        .try_send_blocking(&bytes)
        .map_err(|e| format!("Could not send to TNC: {e}"))?;
    Ok(String::new())
}

/// Write raw bytes with no terminator and no buffering — the console's whole
/// write path. The unit has `ECHO ON`, so what is written comes back on the
/// stream and the pane shows it; nothing is echoed locally.
pub async fn write_raw(bytes: &[u8]) -> Result<(), String> {
    let mut slot = slot().lock().await;
    let session = slot
        .as_mut()
        .ok_or_else(|| "TNC console is not open".to_string())?;
    session
        .writer
        .try_send_blocking(bytes)
        .map_err(|e| format!("Could not send to TNC: {e}"))?;
    Ok(())
}

/// Same as `write_raw`, taking a string: the frontend sends one keystroke (or a
/// paste) at a time, and a control character such as Ctrl-C arrives as the
/// single byte its UTF-8 encoding produces.
pub async fn write_raw_str(text: &str) -> Result<(), String> {
    write_raw(text.as_bytes()).await
}

/// Release the port. `enter_kiss` puts the TNC back in KISS mode first so the
/// next Connect is instant; otherwise it is left at the command prompt, which is
/// what a user who was editing settings probably wants.
pub async fn close(enter_kiss: bool) -> Result<String, String> {
    let mut slot = slot().lock().await;
    let mut session = slot
        .take()
        .ok_or_else(|| "TNC console is not open".to_string())?;

    // Stop streaming before we read the port ourselves: two readers on one tty
    // silently steal each other's bytes, which is the whole reason the console
    // owns the device exclusively.
    session.stop.store(true, Ordering::Relaxed);
    let _ = tokio::time::timeout(Duration::from_millis(1500), &mut session.task).await;
    session.task.abort();

    if !enter_kiss {
        return Ok("Port released; TNC left at the command prompt.".to_string());
    }

    session
        .writer
        .try_send_blocking(b"INTFACE KISS\r")
        .map_err(|e| format!("Could not send INTFACE KISS: {e}"))?;
    let mut reader = session.reader.lock().await;
    let mut reply = Vec::new();
    for _ in 0..8 {
        let chunk = serial::read_for(&mut reader, Duration::from_millis(300)).await;
        if chunk.is_empty() && !reply.is_empty() {
            break;
        }
        reply.extend_from_slice(&chunk);
        if serial::contains(&reply, b"INTFACE was") {
            break;
        }
    }
    if !serial::contains(&reply, b"INTFACE was") {
        // Do NOT send RESET into an unconfirmed mode: that is how a TNC ends up
        // reset in terminal mode while the app believes it is in KISS.
        return Err(format!(
            "TNC did not confirm INTFACE KISS — left at the command prompt. Reply: {}",
            serial::clip(&reply)
        ));
    }

    session
        .writer
        .try_send_blocking(b"RESET\r")
        .map_err(|e| format!("Could not send RESET: {e}"))?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok("TNC returned to KISS mode.".to_string())
}

#[cfg(test)]
mod tests {
    use super::{clean, sanitize_stream};

    #[test]
    fn kiss_exit_echo_never_reaches_the_pane() {
        // The unit echoes our C0 FF C0 exit frame: 0xC0 comes back as a bare
        // `$` (and as U+FFFD through from_utf8_lossy), including glued to the
        // prompt. None of it is information.
        let raw =
            b"\xc0\xff\xc0\r\nKANTRONICS PACKET COMMUNICATOR III VERSION 6.0N\r\ncmd:    $\r\ncmd:";
        let out = clean(raw, true);
        assert!(out.contains("KANTRONICS"), "banner must survive: {out}");
        assert!(out.contains("cmd:"), "prompt must survive: {out}");
        assert!(!out.contains('$'), "echo artifact leaked: {out}");
        assert!(!out.contains('\u{fffd}'), "binary leaked: {out}");
    }

    #[test]
    fn real_hex_parameter_values_are_not_stripped() {
        // DISP prints genuine `$`-prefixed values; only a TRAILING run is an
        // artifact, so these must come through untouched.
        let raw = b"CANLINE  $18 (CTRL-X)\r\nCANPAC   $19 (CTRL-Y)\r\ncmd:";
        let out = clean(raw, false);
        assert!(out.contains("$18"), "lost a real value: {out}");
        assert!(out.contains("$19"), "lost a real value: {out}");
    }

    #[test]
    fn eh_is_dropped_only_while_opening() {
        // `EH?` on a command is the TNC saying it did not understand — that is
        // information the user needs. At open it is just the reaction to our
        // KISS-exit bytes.
        let reply = b"ZZZZZ\r\nEH?\r\ncmd:";
        assert!(clean(reply, false).contains("EH?"));
        assert!(!clean(reply, true).contains("EH?"));
    }

    #[test]
    fn repeated_prompts_are_collapsed() {
        // Every CR the open loop sends is answered with another `cmd:`.
        let raw = b"KANTRONICS PACKET COMMUNICATOR III VERSION 6.0N\r\ncmd:\r\ncmd:\r\ncmd:";
        let out = clean(raw, true);
        assert_eq!(
            out.matches("cmd:").count(),
            1,
            "prompt shown more than once: {out}"
        );
    }

    #[test]
    fn a_single_trailing_dollar_is_still_an_artifact() {
        // 0xC0 echoes back as one `$`; it used to need two to be stripped.
        assert_eq!(clean(b"cmd:$", true), "cmd:");
        assert_eq!(clean(b"cmd: $", true), "cmd:");
    }

    #[test]
    fn all_dollar_lines_are_dropped() {
        let out = clean(b"\r\n  $$\r\ncmd:", true);
        assert_eq!(out, "cmd:");
    }

    #[test]
    fn the_stream_keeps_what_a_terminal_draws() {
        // CR, LF, TAB and backspace are the terminal's control set; everything
        // else non-printable (and the U+FFFD the KISS-exit echo makes) is noise.
        let raw = b"cmd:\x08\x08DISP\r\nCANLINE  $18\tok\x01\x7f\xc0";
        let out = sanitize_stream(raw);
        assert!(out.contains("cmd:"), "prompt lost: {out:?}");
        assert!(out.contains('\u{8}'), "backspace lost: {out:?}");
        assert!(out.contains("CANLINE  $18"), "real value lost: {out:?}");
        assert!(out.contains('\t'), "tab lost: {out:?}");
        assert!(!out.contains('\u{1}'), "control byte leaked: {out:?}");
        assert!(!out.contains('\u{7f}'), "DEL leaked: {out:?}");
        assert!(!out.contains('\u{fffd}'), "binary leaked: {out:?}");
    }

    #[test]
    fn the_stream_does_not_buffer_a_partial_line() {
        // The whole point of raw streaming: a keystroke echo with no newline
        // must reach the pane immediately, or typing is invisible until Enter.
        assert_eq!(sanitize_stream(b"DIS"), "DIS");
    }
}
