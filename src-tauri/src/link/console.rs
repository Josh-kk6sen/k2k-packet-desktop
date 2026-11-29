// ─ TNC command console ─
//
// KISS is a byte pipe: a TNC in KISS mode ignores every ASCII command, so
// "change a setting" means leaving KISS, talking to the command prompt, and
// going back (or not). This module owns that whole mode, one session at a time:
//
//   open   → serial::KISS_EXIT, wait for `cmd:`, hand back the banner text
//   stream → a background reader pushes whatever the TNC says, as it says it
//   send   → write "COMMAND\r" only; the reply arrives on the stream
//   close  → optionally `INTFACE KISS` + `RESET`, then drop the port
//
// The console is a terminal, not a request/response API. It used to read the
// reply inside `send_line`, which meant everything asynchronous — `*** CONNECTED`
// after a `C` (the far end has to answer first), monitor lines, beacons, incoming
// text, the mailbox's `(BBS)>` prompt — sat in the tty buffer until the user
// typed something else. Now one task owns the read half and emits
// `tnc-console-data` events; `send_line` is write-only.
//
// The port stays open between calls, which is why the session lives in a global
// slot rather than being re-opened per command (a re-open would reset the TNC's
// command state and lose the prompt). It is deliberately exclusive: the app
// refuses a KISS connection to the same device while the console is open, and
// the console refuses to open while a KISS connection owns the device — two
// readers on one tty silently steal each other's bytes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use super::serial::{self, SerialConfig, SerialReader, SerialWriter};
use crate::kernel::output::KernelOutput;

struct Session {
    path: String,
    writer: SerialWriter,
    /// Shared with the reader task. `close()` stops the task before touching it.
    reader: Arc<Mutex<SerialReader>>,
    filter: Arc<StdMutex<StreamFilter>>,
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

fn slot() -> &'static Mutex<Option<Session>> {
    static SLOT: OnceLock<Mutex<Option<Session>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn lock_filter(f: &StdMutex<StreamFilter>) -> std::sync::MutexGuard<'_, StreamFilter> {
    // A poisoned filter is not worth killing the console over: it holds text,
    // not state anything else depends on.
    f.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device path if a console session is open.
pub async fn status() -> Option<String> {
    slot().lock().await.as_ref().map(|s| s.path.clone())
}

/// Decide whether one line of TNC output is worth showing, and return it
/// stripped of wire noise.
///
/// In terminal mode the unit echoes the KISS-exit bytes we write first: 0xC0
/// comes back as `$` and the trailing 0xFF 0xC0 draws `EH?`. Neither is
/// information. Only a *trailing* run of `$` is an artifact — `DISP` prints real
/// values like `CANLINE  $18`, which must survive untouched.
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

/// Streaming counterpart of `clean`: the TNC sends fragments, so a line must
/// survive across chunk boundaries. Bytes accumulate in `pending` and only a
/// complete line is emitted; the same noise rules apply, plus two terminal-only
/// ones (collapse repeated prompts, and swallow the echo of what we typed).
struct StreamFilter {
    pending: String,
    last_emitted: Option<String>,
    /// What we last wrote. The unit has `ECHO ON`, so it comes back as a line of
    /// its own and the user would see every command twice.
    echo: Option<(String, Instant)>,
}

impl StreamFilter {
    fn new() -> Self {
        Self {
            pending: String::new(),
            last_emitted: None,
            echo: None,
        }
    }

    fn set_echo(&mut self, line: &str) {
        let line = line.trim();
        self.echo = if line.is_empty() {
            None
        } else {
            Some((line.to_string(), Instant::now()))
        };
    }

    fn push(&mut self, raw: &[u8]) -> Vec<String> {
        let text = String::from_utf8_lossy(raw);
        let mut out = Vec::new();
        for c in text.chars() {
            if c == '\r' || c == '\n' {
                self.flush_into(&mut out);
            } else if is_printable(c) {
                self.pending.push(c);
                // A line that never terminates must not grow without bound:
                // flush what we have so the pane keeps up.
                if self.pending.len() > 1024 {
                    self.flush_into(&mut out);
                }
            }
        }
        out
    }

    fn flush_into(&mut self, out: &mut Vec<String>) {
        let line = std::mem::take(&mut self.pending);
        let Some(line) = clean_line(&line) else {
            return;
        };
        // Our own command, echoed by the TNC. Short-lived: an echo that never
        // matches (the TNC was busy, the text was consumed by a node) must not
        // swallow a genuinely similar line minutes later.
        if let Some((sent, at)) = self.echo.as_ref() {
            if at.elapsed() < Duration::from_secs(5) && line.trim().eq_ignore_ascii_case(sent) {
                self.echo = None;
                return;
            }
        }
        // `cmd:` is a prompt, not the start of a sentence: split it off so a
        // banner or monitor frame lands on its own line the way a terminal
        // redrawing at the prompt would show it.
        for part in split_prompt(&line) {
            if part.trim() == "cmd:"
                && self.last_emitted.as_deref().map(str::trim) == Some("cmd:")
            {
                continue;
            }
            self.last_emitted = Some(part.clone());
            out.push(part);
        }
    }
}

/// The KPC-3 prints `cmd:` with no trailing CR, so whatever arrives next — a
/// `*** CONNECTED` banner, a monitor frame, node text — is glued to it in the
/// byte stream (`cmd:*** CONNECTED to KBANN VIA AUBNOD`). A real terminal
/// redraws at the prompt; here the line is split so the pane reads the same.
fn split_prompt(line: &str) -> Vec<String> {
    const PROMPT: &str = "cmd:";
    let lead_len = line.len() - line.trim_start().len();
    let rest = &line[lead_len..];
    let Some(after) = rest.strip_prefix(PROMPT) else {
        return vec![line.to_string()];
    };
    let after = after.trim();
    if after.is_empty() {
        return vec![line.to_string()];
    }
    let mut out = Vec::with_capacity(2);
    // The prompt keeps its own line; indentation before it belongs there, not to
    // the sentence that follows.
    out.push(PROMPT.to_string());
    out.push(after.to_string());
    out
}

fn spawn_reader(
    reader: Arc<Mutex<SerialReader>>,
    filter: Arc<StdMutex<StreamFilter>>,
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
            let lines = lock_filter(&filter).push(&chunk);
            for line in lines {
                out.emit("tnc-console-data", serde_json::json!({ "text": line }));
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
    let filter = Arc::new(StdMutex::new(StreamFilter::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let task = spawn_reader(reader.clone(), filter.clone(), stop.clone(), out);
    *slot = Some(Session {
        path: path.to_string(),
        writer,
        reader,
        filter,
        stop,
        task,
    });
    Ok(text)
}

/// Send one command line. Write-only: the TNC's answer arrives on the
/// `tnc-console-data` stream, so a command that takes seconds to answer
/// (`C`, `DISP`) no longer blocks the window or strands its output.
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
    lock_filter(&session.filter).set_echo(text);
    Ok(String::new())
}

/// Write raw bytes with no terminator — the console's escape hatch for
/// control characters the input field cannot carry (`Ctrl-C` = the TNC's
/// command character, `COMMAND $03`).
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
    use super::{clean, StreamFilter};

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
    fn a_line_split_across_reads_is_assembled_once() {
        // The reader gets whatever the serial port had; a line can straddle two
        // chunks. Emitting the halves separately is what a naive reader does.
        let mut f = StreamFilter::new();
        assert!(f.push(b"*** CONNE").is_empty());
        let out = f.push(b"CTED to AUBNOD\r\n");
        assert_eq!(out, vec!["*** CONNECTED to AUBNOD".to_string()]);
    }

    #[test]
    fn an_asynchronous_banner_is_emitted_without_a_command_following_it() {
        // The original defect: `C aubnod` returned before the far end answered,
        // so `*** CONNECTED` sat in the buffer until the next send.
        let mut f = StreamFilter::new();
        f.set_echo("C aubnod");
        let out = f.push(b"C aubnod\r\n*** CONNECTED to AUBNOD\r\n");
        assert_eq!(
            out,
            vec!["*** CONNECTED to AUBNOD".to_string()],
            "echo not swallowed, or banner lost"
        );
    }

    #[test]
    fn streaming_echo_suppression_expires() {
        let mut f = StreamFilter::new();
        f.set_echo("MYCALL");
        assert!(f.push(b"MYCALL\r\n").is_empty(), "echo must be swallowed");
        // The echo is used up: the same text arriving again is real output.
        assert_eq!(f.push(b"MYCALL\r\n"), vec!["MYCALL".to_string()]);
    }

    #[test]
    fn streaming_keeps_real_values_and_drops_echo_noise() {
        let mut f = StreamFilter::new();
        let out = f.push(b"\xc0\xff\xc0\r\ncmd:    $\r\nCANLINE  $18 (CTRL-X)\r\ncmd:");
        assert_eq!(
            out,
            vec!["cmd:".to_string(), "CANLINE  $18 (CTRL-X)".to_string()],
            "prompt collapse or $-value handling broke: {out:?}"
        );
    }

    #[test]
    fn streaming_prompt_is_collapsed_only_when_repeated() {
        let mut f = StreamFilter::new();
        assert_eq!(f.push(b"cmd:\r\n"), vec!["cmd:".to_string()]);
        assert!(f.push(b"\r\ncmd:\r\n").is_empty(), "column of prompts");
    }

    #[test]
    fn unterminated_chatter_cannot_grow_without_bound() {
        // A TNC that never sends CR (or a line of binary) must not accumulate
        // forever: over the cap the partial line is flushed as-is.
        let mut f = StreamFilter::new();
        let mut emitted = Vec::new();
        for _ in 0..12 {
            emitted.extend(f.push(&[b'x'; 100]));
        }
        assert!(!emitted.is_empty(), "nothing flushed");
    }

    #[test]
    fn a_prompt_glued_to_a_connect_banner_is_split() {
        // Captured from the unit: `cmd:` has no trailing CR, so the far end's
        // `*** CONNECTED` arrives on the same line and the pane showed
        // `cmd:*** CONNECTED to KBANN VIA AUBNOD`.
        let mut f = StreamFilter::new();
        let out = f.push(b"cmd:*** CONNECTED to KBANN VIA AUBNOD\r\n");
        assert_eq!(
            out,
            vec![
                "cmd:".to_string(),
                "*** CONNECTED to KBANN VIA AUBNOD".to_string()
            ]
        );
    }

    #[test]
    fn a_prompt_glued_to_a_monitor_frame_is_split_then_collapses() {
        // Same mechanism for MONITOR output; the second bare prompt must still
        // be collapsed, which only works if `cmd:` is its own emitted line.
        let mut f = StreamFilter::new();
        let out = f.push(b"cmd:KK6SEN>KBANN,AUBNOD: <<UA>>:\r\n");
        assert_eq!(
            out,
            vec![
                "cmd:".to_string(),
                "KK6SEN>KBANN,AUBNOD: <<UA>>:".to_string()
            ]
        );
        assert_eq!(f.push(b"cmd:\r\n"), vec!["cmd:".to_string()]);
        assert!(f.push(b"cmd:\r\n").is_empty(), "column of prompts");
    }

    #[test]
    fn a_prompt_alone_is_left_untouched() {
        let mut f = StreamFilter::new();
        assert_eq!(f.push(b"cmd:\r\n"), vec!["cmd:".to_string()]);
    }
}