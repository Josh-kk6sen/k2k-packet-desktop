// ── K2K Packet Desktop — serial KISS transport ──────────────────────────
//
// The `serialport` crate is blocking and its boxed `SerialPort` trait object is
// not `Send`, so the port never leaves the thread that opened it. One I/O
// thread owns the port and does both directions:
//
//   * inbound  — polls the port with a short timeout, forwards any bytes it
//                read to the async side over a tokio mpsc channel.
//   * outbound — drains a second tokio mpsc channel and writes it to the port.
//
// `SerialWriter`/`SerialReader` are the async halves that plug into the same
// `AsyncWrite` / `AsyncRead` seams the TCP transport already uses, so the KISS
// reader task and every `client.writer()` call site stay transport-agnostic.

use std::io::{Error as IoError, ErrorKind};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

/// Leave KISS: `C0 FF C0` padded with extra frame ends. A single `C0 FF C0`
/// can be swallowed while the TNC's KISS parser is mid-frame, and then the unit
/// answers nothing at all — the padded form re-syncs it. One definition, used by
/// the console, the connect handshake, and disconnect.
pub(crate) const KISS_EXIT: &[u8] = b"\xc0\xc0\xff\xc0\xc0";

/// Which command dialect a serial TNC speaks. The setup handshake differs
/// between the two families and a wrong one either fails the connect (a healthy
/// OpenTNC rejects `INTFACE KISS`) or, worse, resets a terminal-mode TNC and
/// starts a frame reader against ASCII.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TncDialect {
    /// Kantronics/Kenwood TNC-2 class: `INTFACE KISS` + `RESET`, ack required.
    Kantronics,
    /// OpenTNC (AE6EO firmware / NA6D): `KISS NOW` (or `KISS ON` + `RESTART`),
    /// no `INTFACE`, no `RESET`. The TNC answers nothing on mode switch, so
    /// silence is success.
    OpenTnc,
}

/// The byte sequence that leaves KISS for the given dialect. OpenTNC documents
/// the bare `C0 FF C0`; a Kantronics replies best to the padded form.
pub fn kiss_exit(dialect: TncDialect) -> &'static [u8] {
    match dialect {
        TncDialect::Kantronics => KISS_EXIT,
        TncDialect::OpenTnc => b"\xc0\xff\xc0",
    }
}

/// OpenTNC's AGWPE reader consumes a fixed 36-byte header, so any junk left in
/// its buffer shifts every following frame off a header boundary. 3 escape
/// bytes + 33 zeros = one whole bogus header (dataKind `0` → no handler), which
/// re-aligns the parser so the `Q` frame that follows is read cleanly.
const AGW_NULL_REALIGN: usize = 33;

/// Bytes that return an OpenTNC to its command console from **any** state — the
/// console, KISS, or AGWPE — without knowing which one it is in. This is what
/// makes "always free the TNC on disconnect" possible: an in-memory record of
/// what mode we entered is not trustworthy (a crash or a window close clears it
/// while the TNC stays in-mode), so the escape must not depend on it.
///
/// Safe in all three states:
/// * **KISS** — `C0 FF C0` comes first and alone, so it leaves KISS with no
///   phantom frame queued for transmission; the rest then lands on the console.
/// * **AGWPE** — the three escape bytes land in the header buffer; the 33 zeros
///   complete that bogus header, and the following `Q` frame is then parsed on a
///   clean boundary and exits AGWPE (`Q_handler`).
/// * **Console** — every byte is inert or an unknown command.
///
/// A trailing CR wakes the prompt so the next program sees a live `cmd:`.
pub fn console_reset(dialect: TncDialect) -> Vec<u8> {
    match dialect {
        TncDialect::Kantronics => {
            let mut v = KISS_EXIT.to_vec();
            v.push(b'\r');
            v
        }
        TncDialect::OpenTnc => {
            let mut v = kiss_exit(TncDialect::OpenTnc).to_vec();
            v.extend(std::iter::repeat(0u8).take(AGW_NULL_REALIGN));
            v.extend_from_slice(&crate::agw::build_exit());
            v.push(b'\r');
            v
        }
    }
}

/// Send [`console_reset`] and wait for the `cmd:` prompt. Returns whether the
/// console answered. Bounded retries: leaving a mode is followed by the
/// power-up banner, which can take a moment.
pub async fn reset_to_console(
    writer: &mut SerialWriter,
    reader: &mut SerialReader,
    dialect: TncDialect,
) -> Result<bool, String> {
    writer
        .try_send_blocking(&console_reset(dialect))
        .map_err(|e| format!("Could not send console reset: {e}"))?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut seen = Vec::new();
    for _ in 0..8 {
        writer
            .try_send_blocking(b"\r")
            .map_err(|e| format!("Could not send CR: {e}"))?;
        let chunk = read_for(reader, Duration::from_millis(350)).await;
        if chunk.is_empty() && !seen.is_empty() {
            break;
        }
        seen.extend_from_slice(&chunk);
        if contains(&seen, b"cmd:") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How long the I/O thread blocks in `read()` before it checks its outbound
/// queue. 10 ms keeps TX latency invisible at 9600 baud without spinning.
const POLL_TIMEOUT_MS: u64 = 10;
/// Outbound chunk queue depth. At 9600 baud the port drains far faster than
/// the engine can fill this; it exists only so a stalled port cannot grow
/// memory without bound.
const OUT_QUEUE: usize = 1024;

/// One serialised device, e.g. `/dev/ttyUSB0` or `COM5`.
pub struct SerialConfig {
    pub path: String,
    pub baud: u32,
}

/// Error text the operator can act on: name the port and the baud.
fn open_error(path: &str, baud: u32, detail: &str) -> String {
    format!("Could not open {path} at {baud} baud — {detail}")
}

/// The blocking side. Owns the port; never crosses a thread boundary.
struct SerialIo {
    port: Box<dyn serialport::SerialPort>,
    outbound: mpsc::Receiver<Vec<u8>>,
    inbound: mpsc::Sender<Vec<u8>>,
}

impl SerialIo {
    fn run(mut self) {
        let mut buf = [0u8; 1024];
        loop {
            // ── outbound first: keep TX latency low ──
            match self.outbound.try_recv() {
                Ok(bytes) => {
                    if let Err(e) = self.port.write_all(&bytes) {
                        log::warn!("serial: write failed: {e}");
                        break;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }

            // ── inbound: one short read per pass ──
            match self.port.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    if self.inbound.blocking_send(buf[..n].to_vec()).is_err() {
                        break; // async side gone
                    }
                }
                Err(e) if e.kind() == ErrorKind::TimedOut => {}
                Err(e) => {
                    // Unplugged USB adapter lands here. Dropping the senders
                    // makes the async reader see EOF, which the KISS reader
                    // task already treats as a disconnect.
                    log::warn!("serial: read failed: {e}");
                    break;
                }
            }
        }
        log::info!("serial: I/O thread exiting");
    }
}

/// Async write half — every `client.writer()` write lands here.
pub struct SerialWriter {
    tx: mpsc::Sender<Vec<u8>>,
}

/// Async read half — fed to the KISS frame reader.
pub struct SerialReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

/// Open the port and start the I/O thread. Returns the two async halves.
pub fn open(cfg: &SerialConfig) -> Result<(SerialWriter, SerialReader), String> {
    let port = serialport::new(&cfg.path, cfg.baud)
        .timeout(Duration::from_millis(POLL_TIMEOUT_MS))
        .open()
        .map_err(|e| open_error(&cfg.path, cfg.baud, &e.to_string()))?;

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);

    let io = SerialIo {
        port,
        outbound: out_rx,
        inbound: in_tx,
    };
    std::thread::Builder::new()
        .name("k2k-serial".into())
        .spawn(move || io.run())
        .map_err(|e| {
            open_error(
                &cfg.path,
                cfg.baud,
                &format!("could not start I/O thread: {e}"),
            )
        })?;

    log::info!("serial: {} open at {} baud", cfg.path, cfg.baud);
    Ok((
        SerialWriter { tx: out_tx },
        SerialReader {
            rx: in_rx,
            buf: Vec::new(),
            pos: 0,
        },
    ))
}

/// Put the TNC into KISS mode before the binary stream starts — as a
/// handshake, not a timed script.
///
/// A blind sequence is not safe here: if `INTFACE KISS` lands while the TNC is
/// still leaving KISS, it is dropped, `RESET` resets it in TERMINAL mode, and
/// the app happily starts a KISS reader against a TNC that is echoing ASCII.
/// The echo is then parsed as inbound frames (our own transmission back, minus
/// the KISS port byte) — phantom packets instead of an error. So every step
/// waits for the TNC to say it happened, and a TNC that never acknowledges is
/// reported, not assumed.
pub async fn enter_kiss(
    writer: &mut SerialWriter,
    reader: &mut SerialReader,
    dialect: TncDialect,
) -> Result<(), String> {
    // 1) Always return to the command console first, whatever mode a previous
    // session (or a crash) left the TNC in — KISS, AGWPE, or none — then demand
    // the prompt before touching the mode. Without this an OpenTNC stranded in
    // AGWPE silently ignores the KISS handshake below.
    if !reset_to_console(writer, reader, dialect).await? {
        return Err(
            "TNC is not answering in command mode at this baud. Check the baud rate \
             (ABAUD), that the TNC is powered, and that no other program holds the port."
                .to_string(),
        );
    }

    match dialect {
        // Kantronics/TNC-2: switch the interface and require the acknowledgement.
        // The TNC answers "INTFACE was <old>"; anything else means it did not
        // take, and continuing would leave us talking KISS to a terminal-mode TNC.
        TncDialect::Kantronics => {
            writer
                .try_send_blocking(b"INTFACE KISS\r")
                .map_err(|e| format!("Could not send INTFACE KISS: {e}"))?;
            let mut reply = Vec::new();
            for _ in 0..8 {
                let chunk = read_for(reader, Duration::from_millis(300)).await;
                if chunk.is_empty() && !reply.is_empty() {
                    break;
                }
                reply.extend_from_slice(&chunk);
                if contains(&reply, b"INTFACE was") {
                    break;
                }
            }
            if !contains(&reply, b"INTFACE was") {
                return Err(format!(
                    "TNC did not accept INTFACE KISS — it is not in KISS mode, so connecting \
                     would transmit raw bytes into a terminal. Reply: {}",
                    clip(&reply)
                ));
            }

            // RESET applies the mode. Silence after this is the success case.
            writer
                .try_send_blocking(b"RESET\r")
                .map_err(|e| format!("Could not send RESET: {e}"))?;
            tokio::time::sleep(Duration::from_millis(400)).await;
            log::info!("serial: TNC acknowledged INTFACE KISS; KISS mode active");
        }
        // OpenTNC: `KISS NOW` switches immediately, and the TNC sends no
        // acknowledgement — silence is the success case, not a failure. There
        // is no `RESET` on this firmware; sending one would do nothing (or be
        // read as frame bytes), so it is skipped entirely.
        TncDialect::OpenTnc => {
            writer
                .try_send_blocking(b"KISS NOW\r")
                .map_err(|e| format!("Could not send KISS NOW: {e}"))?;
            // Give the firmware a moment to switch before the frame reader
            // starts consuming the stream.
            tokio::time::sleep(Duration::from_millis(500)).await;
            log::info!("serial: sent KISS NOW; OpenTNC KISS mode active");
        }
    }

    // 5) Discard whatever the terminal-mode session left in the pipe (banner,
    // echoed commands) so the KISS frame reader starts on a clean stream.
    let _ = read_for(reader, Duration::from_millis(300)).await;
    Ok(())
}

/// Put an OpenTNC into AGWPE-over-serial mode before the AGWPE frame stream
/// starts.
///
/// OpenTNC's `AGWPE NOW` switches immediately (firmware prints "Entering AGW
/// mode.  Send Q packets to exit", then waits a second before the mode is live).
/// Unlike the Kantronics KISS handshake there is no `INTFACE`/`RESET` and no
/// acknowledgement of the mode switch — so this cannot confirm success, and must
/// not demand one. A prior session that did not revert leaves the console silent
/// (OpenTNC is stuck in KISS or AGWPE); [`reset_to_console`] is sent first to
/// free it from *either* mode before `AGWPE NOW`, so the entry always starts from
/// a known console and never injects ASCII into a live AGWPE stream.
pub async fn enter_agwpe(
    writer: &mut SerialWriter,
    reader: &mut SerialReader,
) -> Result<(), String> {
    // Always return to the command console first, whatever mode a previous
    // session (or a crash) left the TNC in — KISS, AGWPE, or none.
    if !reset_to_console(writer, reader, TncDialect::OpenTnc).await? {
        return Err(
            "TNC did not answer in command mode — check the port and the baud rate.".to_string(),
        );
    }

    // The AGWPE command is HIDDEN in Normal console mode — `AGWPE NOW` is
    // rejected with "Unknown command: AGWPE" until expert mode is on (the
    // command only appears in `help` after `MODE expert`). Send it first.
    // Verified on hardware: NA6D, 2026-12.
    writer
        .try_send_blocking(b"MODE expert\r")
        .map_err(|e| format!("Could not send MODE expert: {e}"))?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = read_for(reader, Duration::from_millis(300)).await;
    writer
        .try_send_blocking(b"AGWPE NOW\r")
        .map_err(|e| format!("Could not send AGWPE NOW: {e}"))?;
    // The firmware sleeps ~1 s after printing "Entering AGW mode…" before the
    // mode is active; wait past that, then discard the banner text.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let _ = read_for(reader, Duration::from_millis(300)).await;
    log::info!("serial: MODE expert + AGWPE NOW sent; OpenTNC AGWPE mode active");
    Ok(())
}

/// Read whatever arrives within `dur`. Returns early on EOF.
pub(crate) async fn read_for(reader: &mut SerialReader, dur: Duration) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            break;
        }
        let mut buf = [0u8; 256];
        match tokio::time::timeout(remain, reader.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
        }
    }
    out
}

pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Printable version of a TNC reply for an error message.
pub(crate) fn clip(bytes: &[u8]) -> String {
    let s: String = bytes
        .iter()
        .map(|b| {
            if (0x20..0x7f).contains(b) || *b == b'\n' {
                *b as char
            } else {
                '.'
            }
        })
        .collect();
    let s = s.trim().replace('\n', " / ");
    if s.len() > 160 {
        format!("{}…", &s[..160])
    } else if s.is_empty() {
        "(nothing)".to_string()
    } else {
        s
    }
}

impl SerialWriter {
    /// Queue bytes from a synchronous context (the connect path, before the
    /// async reader task is running).
    pub fn try_send_blocking(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.tx.try_send(bytes.to_vec()).map_err(|e| format!("{e}"))
    }
}

impl AsyncWrite for SerialWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        // Backpressure is effectively impossible here (see OUT_QUEUE), so a
        // self-wake on a full queue is the simple correct answer: the I/O
        // thread drains within POLL_TIMEOUT_MS and we are polled again.
        match self.tx.try_send(buf.to_vec()) {
            Ok(()) => Poll::Ready(Ok(buf.len())),
            Err(mpsc::error::TrySendError::Full(_)) => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(IoError::new(
                ErrorKind::BrokenPipe,
                "serial port closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        // The I/O thread writes as soon as it sees the chunk; there is nothing
        // buffered on this side to flush.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for SerialReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<(), IoError>> {
        loop {
            if self.pos < self.buf.len() {
                let n = (self.buf.len() - self.pos).min(buf.remaining());
                buf.put_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                // Sender dropped: port gone or I/O thread exited. EOF, not an
                // error — the KISS reader already treats EOF as a disconnect.
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Enumerate serial ports for the settings dropdown.
///
/// Filters the kernel's placeholder ttys (`/dev/ttyS0`…`/dev/ttyS31` on Linux,
/// which exist on every install with nothing behind them and would otherwise
/// bury the real adapter 32 entries down the list) and puts described adapters
/// first. A path the user typed by hand is never filtered — that happens in the
/// UI, which accepts free text as well as the enumerated values.
pub fn list_ports() -> Vec<(String, String)> {
    let mut ports: Vec<(String, String)> = match serialport::available_ports() {
        Ok(ports) => ports
            .into_iter()
            .map(|p| {
                let desc = match p.port_type {
                    serialport::SerialPortType::UsbPort(info) => {
                        let mut s = info.product.unwrap_or_default().trim().to_string();
                        if let Some(m) = info.manufacturer {
                            let m = m.trim().to_string();
                            if s.is_empty() {
                                s = m;
                            } else {
                                s = format!("{s} ({m})");
                            }
                        }
                        if s.is_empty() {
                            "USB serial".to_string()
                        } else {
                            s
                        }
                    }
                    serialport::SerialPortType::PciPort => "PCI serial".to_string(),
                    serialport::SerialPortType::BluetoothPort => "Bluetooth serial".to_string(),
                    serialport::SerialPortType::Unknown => String::new(),
                };
                (p.port_name, desc)
            })
            .collect(),
        Err(e) => {
            log::warn!("serial: port enumeration failed: {e}");
            Vec::new()
        }
    };

    ports.retain(|(name, desc)| !is_placeholder_tty(name, desc));
    ports.extend(by_id_ports());
    // USB adapters first (that is what a TNC is plugged into), then other real
    // ports, then anything left undescribed; alphabetical within each rank.
    ports.sort_by(|a, b| port_rank(&a.1).cmp(&port_rank(&b.1)).then(a.0.cmp(&b.0)));
    ports
}

/// `/dev/serial/by-id/*` names are stable across USB re-enumeration, which is the
/// only way to keep a two-adapter rig on the same setting when the kernel swaps
/// `ttyUSB0`/`ttyUSB1` between boots. `available_ports()` never reports them, and
/// since the field is a plain `<select>` (no hand typing) they have to come from
/// the scan or they are unreachable.
fn by_id_ports() -> Vec<(String, String)> {
    const DIR: &str = "/dev/serial/by-id";
    let entries = match std::fs::read_dir(DIR) {
        Ok(e) => e,
        Err(_) => return Vec::new(), // not Linux, or no such adapters
    };
    let mut out: Vec<(String, String)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            by_id_entry(
                path.to_string_lossy().as_ref(),
                std::fs::read_link(&path).ok(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// One `by-id` entry: the symlink is the port, the file it resolves to is what
/// the user recognises. Split out from the directory walk so it can be tested
/// without real hardware.
fn by_id_entry(link: &str, target: Option<std::path::PathBuf>) -> Option<(String, String)> {
    let tty = target?.file_name()?.to_string_lossy().to_string();
    if tty.is_empty() {
        return None;
    }
    Some((link.to_string(), format!("stable name \u{2192} {tty}")))
}

/// A kernel placeholder tty: no hardware, no description, just a name the
/// driver fabricates at boot. Real ports (USB, PCI, Bluetooth) always get a
/// description from `available_ports`; a bare `ttyS<N>` with an empty one is
/// noise. Anything else — including a hand-typed path, which never reaches
/// this function — is kept.
fn port_rank(desc: &str) -> u8 {
    if desc.starts_with("USB") {
        0
    } else if desc.is_empty() {
        2
    } else {
        1
    }
}

fn is_placeholder_tty(name: &str, desc: &str) -> bool {
    desc.is_empty() && name.starts_with("/dev/ttyS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The async halves are the only new seam the KISS engine sees, so prove
    /// they move bytes faithfully: every value 0..=255 both directions, in
    /// chunks, with no reordering.
    #[tokio::test]
    async fn async_halves_are_byte_transparent() {
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
        let mut writer = SerialWriter { tx: out_tx };
        let mut reader = SerialReader {
            rx: in_rx,
            buf: Vec::new(),
            pos: 0,
        };

        let payload: Vec<u8> = (0u16..=255).map(|b| b as u8).collect();

        // write half → I/O thread queue
        writer.write_all(&payload).await.unwrap();
        let queued = out_rx.recv().await.unwrap();
        assert_eq!(queued, payload, "write half altered the bytes");

        // I/O thread queue → read half
        in_tx.send(payload.clone()).await.unwrap();
        let mut got = vec![0u8; payload.len()];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(got, payload, "read half altered the bytes");
    }

    /// A closed port (I/O thread exited) must look like EOF, not an error: the
    /// KISS reader already treats EOF as a disconnect, and an error here would
    /// surface as a spurious "KISS write error" instead.
    #[tokio::test]
    async fn closed_port_reads_as_eof() {
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
        let mut reader = SerialReader {
            rx: in_rx,
            buf: Vec::new(),
            pos: 0,
        };
        drop(in_tx);
        let mut byte = [0u8; 1];
        let n = reader.read(&mut byte).await.unwrap();
        assert_eq!(n, 0, "dropped port should read as EOF");
    }

    /// Writing after the port closed must be a BrokenPipe, not a panic or a
    /// silent success — that is how the app learns the TNC went away mid-frame.
    #[tokio::test]
    async fn write_after_close_is_broken_pipe() {
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
        drop(out_rx);
        let mut writer = SerialWriter { tx: out_tx };
        let err = writer.write_all(b"x").await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    }

    /// A `by-id` symlink is listed under its stable name with the device it
    /// points at; a broken or unreadable link is skipped rather than listed as a
    /// port that cannot be opened.
    #[test]
    fn by_id_entries_use_the_stable_name_and_reported_target() {
        let got = by_id_entry(
            "/dev/serial/by-id/usb-FTDI_FT232R_USB_UART_A10K4H7Q-if00-port0",
            Some(std::path::PathBuf::from("../../ttyUSB0")),
        );
        let (name, desc) = got.expect("a resolvable link must be listed");
        assert_eq!(
            name,
            "/dev/serial/by-id/usb-FTDI_FT232R_USB_UART_A10K4H7Q-if00-port0"
        );
        assert_eq!(desc, "stable name \u{2192} ttyUSB0");
        assert!(by_id_entry("/dev/serial/by-id/dead", None).is_none());
    }

    /// The port list must not bury a real adapter behind 32 phantom ttys — but
    /// it must never hide something that could be real either.
    #[test]
    fn placeholder_ttys_filtered_real_ports_kept() {
        assert!(is_placeholder_tty("/dev/ttyS0", ""));
        assert!(is_placeholder_tty("/dev/ttyS31", ""));
        assert!(!is_placeholder_tty("/dev/ttyS4", "PCI serial"));
        assert!(!is_placeholder_tty("/dev/ttyUSB0", "USB-Serial Controller"));
        assert!(
            !is_placeholder_tty("/dev/ttyACM0", ""),
            "unknown ACM port is kept"
        );
        assert!(
            !is_placeholder_tty("COM5", ""),
            "non-Linux names are untouched"
        );
    }

    /// A minimal TNC simulator: answers a CR with a prompt, and `INTFACE KISS`
    /// with the Kantronics acknowledgement. Returns the outbound bytes the
    /// handshake emitted, once the writer is dropped.
    fn dialect_harness() -> (SerialWriter, SerialReader, tokio::task::JoinHandle<Vec<u8>>) {
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
        let writer = SerialWriter { tx: out_tx };
        let reader = SerialReader {
            rx: in_rx,
            buf: Vec::new(),
            pos: 0,
        };
        let sim = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(chunk) = out_rx.recv().await {
                seen.extend_from_slice(&chunk);
                if contains(&chunk, b"INTFACE KISS") {
                    let _ = in_tx.send(b"\r\nINTFACE was TERMINAL\r\n".to_vec()).await;
                } else if contains(&chunk, b"\r") {
                    let _ = in_tx.send(b"\r\ncmd: ".to_vec()).await;
                }
            }
            seen
        });
        (writer, reader, sim)
    }

    /// OpenTNC must be driven with `KISS NOW` — never `INTFACE` or `RESET`, which
    /// the firmware does not implement (a healthy unit rejects the whole
    /// handshake with "TNC did not accept INTFACE KISS").
    #[tokio::test]
    async fn opentnc_dialect_sends_kiss_now_and_never_intface() {
        let (mut w, mut r, sim) = dialect_harness();
        enter_kiss(&mut w, &mut r, TncDialect::OpenTnc)
            .await
            .expect("OpenTNC handshake must succeed on silence after KISS NOW");
        drop(w);
        let sent = sim.await.unwrap();
        assert!(
            contains(&sent, b"KISS NOW"),
            "expected KISS NOW, got {:?}",
            clip(&sent)
        );
        assert!(
            !contains(&sent, b"INTFACE"),
            "OpenTNC must not send INTFACE: {:?}",
            clip(&sent)
        );
        assert!(
            !contains(&sent, b"RESET"),
            "OpenTNC must not send RESET: {:?}",
            clip(&sent)
        );
    }

    /// The Kantronics path is unchanged: `INTFACE KISS` whose ack is required,
    /// then `RESET`.
    #[tokio::test]
    async fn kantronics_dialect_still_requires_intface_ack() {
        let (mut w, mut r, sim) = dialect_harness();
        enter_kiss(&mut w, &mut r, TncDialect::Kantronics)
            .await
            .expect("Kantronics handshake succeeds when the ack arrives");
        drop(w);
        let sent = sim.await.unwrap();
        assert!(
            contains(&sent, b"INTFACE KISS"),
            "expected INTFACE KISS: {:?}",
            clip(&sent)
        );
        assert!(
            contains(&sent, b"RESET"),
            "expected RESET after the ack: {:?}",
            clip(&sent)
        );
    }

    /// The exit sequence differs by dialect: OpenTNC documents the bare
    /// `C0 FF C0`; a Kantronics re-syncs best on the padded form.
    #[test]
    fn kiss_exit_differs_by_dialect() {
        assert_eq!(kiss_exit(TncDialect::OpenTnc), b"\xc0\xff\xc0");
        assert_eq!(kiss_exit(TncDialect::Kantronics), KISS_EXIT);
    }

    /// `AGWPE` is hidden in Normal console mode, so the entry must send
    /// `MODE expert` first — otherwise the TNC answers "Unknown command: AGWPE"
    /// and never enters AGWPE. Verified on hardware (NA6D).
    #[tokio::test]
    async fn agwpe_entry_sends_mode_expert_before_agwpe_now() {
        let (mut w, mut r, sim) = dialect_harness();
        enter_agwpe(&mut w, &mut r)
            .await
            .expect("AGWPE entry must succeed when a prompt is present");
        drop(w);
        let sent = sim.await.unwrap();
        let expert = sent.windows(11).position(|x| x == b"MODE expert");
        let agwpe = sent.windows(9).position(|x| x == b"AGWPE NOW");
        assert!(expert.is_some(), "expected MODE expert: {:?}", clip(&sent));
        assert!(agwpe.is_some(), "expected AGWPE NOW: {:?}", clip(&sent));
        assert!(
            expert.unwrap() < agwpe.unwrap(),
            "MODE expert must precede AGWPE NOW"
        );
    }

    /// `console_reset` must be safe from every mode: the KISS escape comes
    /// first and alone (so no phantom frame is queued for transmission), then a
    /// NUL run lands an AGWPE parser back on a 36-byte header boundary, then a
    /// well-formed `Q` frame exits AGWPE.
    #[test]
    fn console_reset_is_state_independent() {
        let seq = console_reset(TncDialect::OpenTnc);
        assert_eq!(&seq[..3], b"\xc0\xff\xc0", "KISS escape must come first");
        let q = 3 + AGW_NULL_REALIGN; // 3 escape + 33 pad = one whole header
        assert!(seq[q..q + 3].iter().all(|b| *b == 0), "realign padding");
        assert_eq!(seq[q + 4], b'Q', "Q frame dataKind on the header boundary");
        assert_eq!(seq.len(), q + 36 + 1, "Q frame then a trailing CR");
        assert_eq!(*seq.last().unwrap(), b'\r');
    }

    /// A Kantronics gets only its own KISS exit — never AGWPE bytes, which its
    /// command parser would echo as junk.
    #[test]
    fn console_reset_kantronics_is_just_the_exit() {
        let seq = console_reset(TncDialect::Kantronics);
        assert!(seq.starts_with(KISS_EXIT));
        assert_eq!(*seq.last().unwrap(), b'\r');
        assert!(!seq.contains(&b'Q'), "no AGWPE frame for a Kantronics");
    }

    /// Entry always frees the TNC from a leftover mode before switching: the
    /// state-independent reset is the first thing on the wire.
    #[tokio::test]
    async fn entry_resets_before_switching_mode() {
        for dialect in [TncDialect::OpenTnc, TncDialect::Kantronics] {
            let (mut w, mut r, sim) = dialect_harness();
            enter_kiss(&mut w, &mut r, dialect).await.unwrap();
            drop(w);
            let sent = sim.await.unwrap();
            assert!(
                sent.starts_with(&console_reset(dialect)),
                "reset must precede the {:?} handshake",
                dialect
            );
        }
    }

    /// AGWPE entry resets to the console first, so an OpenTNC stranded in KISS
    /// by a previous session still gets its `MODE expert` + `AGWPE NOW`.
    #[tokio::test]
    async fn agwpe_entry_resets_before_expert_mode() {
        let (mut w, mut r, sim) = dialect_harness();
        enter_agwpe(&mut w, &mut r).await.unwrap();
        drop(w);
        let sent = sim.await.unwrap();
        assert!(sent.starts_with(&console_reset(TncDialect::OpenTnc)));
    }
}
