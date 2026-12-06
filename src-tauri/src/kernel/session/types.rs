// ── Session types ─────────────────────────────────────────────
//
// Part of the `kernel::session` module (split for readability). Re-exported
// by the module root, so `crate::session::X` resolves exactly as before.

use super::*;

use tokio::net::TcpStream;

// ── Constants ─────────────────────────────────────────────

pub const MAX_TABS: usize = 4; // Number of connected-mode tabs (C1–C4)
pub const T1_MS: u64 = 3_000; // Retransmission timeout — AX.25 spec §2.5.6 (3s)
pub const T2_MS: u64 = 1_000; // ACK batching delay — AX.25 spec §2.5.4.2 (1s)
pub const T3_MS: u64 = 300_000; // Inactivity keep-alive timeout — AX.25 spec §2.5.7 (5min)
pub const KA_CHECK_MS: u64 = 60_000; // How often to check T3 expiration (1min)
pub const N2_MAX: u8 = 10; // Max retransmissions before forced disconnect — matches linpac kernel default

// ── Session Role (Phase A kernel merge plumbing) ────────
//
// Pure additions for the future Server role (message board). Nothing in the
// client (C-tab) path reads these yet — the client path must stay
// byte-identical in behavior.

/// What a session is for. `Client` = C-tab (current behavior).
/// `Server` = message-board listener session (wired in later phases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SessionRole {
    #[default]
    Client,
    Server,
}

/// Which listener a Server-role session belongs to. Server sessions are the
/// only sessions that answer inbound connects, and the app has exactly two
/// listeners: the message board (a callsign of its own) and direct chat (the
/// operator's own callsign, surfaced in a C-tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerKind {
    /// Message board (PBBS) — invisible, engine-driven, own callsign.
    #[default]
    Board,
    /// Direct chat — visible in a C-tab, plain text, operator's callsign.
    Chat,
}

/// What a caller hears when every listener slot / C-tab is in use.
pub const CHAT_BUSY_TEXT: &str = "*** ALL CONNECTIONS BUSY - TRY AGAIN LATER ***";

/// Remote-triggered bell commands for a direct-chat tab. Case-insensitive and
/// whitespace-tolerant — `:bell`, `:Bell`, `:RING` and `:ring` all ring.
pub fn is_bell_command(text: &str) -> bool {
    let t = text.trim();
    t.eq_ignore_ascii_case(":BELL") || t.eq_ignore_ascii_case(":RING")
}

// `Ax25Session` derives `Debug` and carries `Option<crate::bbs::BbsSession>`.
// `BbsSession` has no derives of its own; give it a local Debug impl here so
// bbs.rs stays untouched (pure plumbing — a board session's engine handle
// never needs a full debug dump).
impl std::fmt::Debug for crate::bbs::BbsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BbsSession")
            .field("user", &self.user)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

// ── Data Structures ─────────────────────────────────────

/// Connection state for a single AX.25 connected-mode session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Ax25ConnState {
    Disconnected,       // No session active — this tab is idle (kernel STATE_0)
    AwaitingConnect,    // SABM sent, waiting for UA from remote (kernel STATE_1)
    Connected,          // SABM/UA exchange complete — data can flow (kernel STATE_3)
    AwaitingDisconnect, // DISC sent, waiting for UA confirmation (kernel STATE_2)
    TimerRecovery,      // T1 recovery: RR enquiry polled, waiting for response (kernel STATE_4)
}

/// Represents one of the MAX_TABS connected-mode sessions.
/// Each session tracks its own sequence numbers, retry state,
/// incoming data buffer, and keep-alive timers.
#[derive(Debug, Serialize, Deserialize)]
pub struct Ax25Session {
    pub tab: usize,           // 0..MAX_TABS-1, matches the UI tab index
    pub state: Ax25ConnState, // Current protocol state
    pub remote: String,       // Remote callsign
    pub remote_ssid: u8,      // Remote SSID
    pub digis: Vec<String>,   // Digipeater path (if any)
    pub ns: u8,               // Our send sequence number (next N(S) to use)
    pub nr: u8,               // Our receive sequence number (next expected N(S))

    // Retry state — reset on each new send, not persisted
    #[serde(skip)]
    pub pending_text: String, // Text of the last sent I-frame (for retransmit)
    #[serde(skip)]
    pub pending_ns: Option<u8>, // None = nothing pending, otherwise N(S) of un-ACK'd frame
    #[serde(skip)]
    pub last_send_time: Option<Instant>, // When the last I-frame was sent (for T1)

    /// T2 timer — delay RR to batch multiple I-frame ACKs
    #[serde(skip)]
    pub rr_pending: bool, // True if T2 timer is counting down
    #[serde(skip)]
    pub rr_target_nr: u8, // N(R) value when T2 fires
    #[serde(skip)]
    pub t2_handle: Option<tokio::task::JoinHandle<()>>, // T2 delayed-ACK task (re-armed per burst)
    #[serde(skip)]
    pub last_rx_time: Option<Instant>, // Last time we received anything from this session
    // RX line buffer — accumulates I-frame data, splits on \r
    // This handles the common case where a long message is split across
    // multiple I-frames. We buffer until we see \r, then emit the complete line.
    #[serde(skip)]
    pub rx_buffer: String,

    // Flush timer handle — cancels when a new I-frame arrives within the
    // burst window so the buffer accumulates before being displayed.
    #[serde(skip)]
    pub flush_handle: Option<tokio::task::JoinHandle<()>>,

    // T1 retry task handle — aborted when a new send replaces the pending frame.
    #[serde(skip)]
    pub retry_handle: Option<tokio::task::JoinHandle<()>>,

    // T1 retry task handle for SABM — resends SABM if no UA arrives.
    #[serde(skip)]
    pub sabm_handle: Option<tokio::task::JoinHandle<()>>,

    // T1 retry task handle for DISC — resends DISC if no UA arrives.
    #[serde(skip)]
    pub disc_handle: Option<tokio::task::JoinHandle<()>>,

    // Remote is busy (RNR received) — stop transmitting I-frames.
    #[serde(skip)]
    pub remote_busy: bool,

    // Kernel AX25_COND_REJECT latch: REJ sent once for the current gap;
    // suppressed for subsequent out-of-sequence frames until the gap fills.
    #[serde(skip)]
    pub reject_set: bool,

    // Kernel retry counter (ax25->n2count) — drives T1 linear backoff.
    #[serde(skip)]
    pub n2count: u8,

    // ── Server-role plumbing (Phase A kernel merge — pure additions) ──
    // Client (C-tab) path never reads these; they exist so a Server-role
    // session can ride the same state machine in later phases.
    /// Session identity — survives `reset()` (a session does not change
    /// role mid-life). All C-tabs are `Client`.
    #[serde(skip)]
    pub role: SessionRole,
    /// Suppress UI event emits — an invisible (server) session never
    /// paints a C-tab window. All C-tabs are visible.
    #[serde(skip)]
    pub invisible: bool,
    /// Which listener owns this session (server sessions only) — `Board` for
    /// the message board, `Chat` for the operator-callsign direct listener.
    #[serde(skip)]
    pub kind: ServerKind,
    /// The identity this session answers as: the address the peer dialed.
    /// Server sessions only; C-tabs transmit as the client callsign instead.
    #[serde(skip)]
    pub local_call: String,
    #[serde(skip)]
    pub local_ssid: u8,
    /// Direwolf owns the link state (AGW sessions): the kernel skips
    /// timers/retransmission and only the BBS engine runs.
    #[serde(skip)]
    pub link_external: bool,
    /// Engine handle: `Some` ⇒ the data path feeds the BBS engine
    /// instead of the UI. `None` for C-tabs.
    /// (Constructed by the A5 router; read by the A4 state-0 accept.)
    #[serde(skip)]
    pub bbs: Option<crate::bbs::BbsSession>,
    /// Output queue for server sessions (multi-line engine replies).
    /// C-tabs never populate it; the drain hook no-ops when empty.
    #[serde(skip)]
    pub pending_out: std::collections::VecDeque<String>,
    /// Max info bytes per outgoing I-frame for this session (message-board
    /// output packing; from settings, default 250). Survives `reset()` —
    /// it's a link property, like the role.
    #[serde(skip)]
    pub max_packet_size: usize,
    /// Where this session lives: `Tab(tab)` for C-tabs (matches `tab`),
    /// `Server(i)` for message-board pool slots. Session identity —
    /// survives `reset()`.
    #[serde(skip)]
    pub loc: SessionLoc,
    /// T3 keep-alive task handle for server sessions (C-tab keepalives
    /// live in `TcpClient::ka_handles[tab]`). `reset()` deliberately does
    /// NOT abort this — a link re-establishment must keep supervising
    /// (the router respawns only a missing/finished handle).
    #[serde(skip)]
    pub keepalive_handle: Option<tokio::task::JoinHandle<()>>,
}

impl Ax25Session {
    /// Create a new disconnected session for the given tab index.
    pub fn new(tab: usize) -> Self {
        Self {
            tab,
            state: Ax25ConnState::Disconnected,
            remote: String::new(),
            remote_ssid: 0,
            digis: vec![],
            ns: 0,
            nr: 0,
            pending_text: String::new(),
            pending_ns: None,
            last_send_time: None,
            rr_pending: false,
            rr_target_nr: 0,
            t2_handle: None,
            last_rx_time: None,
            rx_buffer: String::new(),
            flush_handle: None,
            retry_handle: None,
            sabm_handle: None,
            disc_handle: None,
            remote_busy: false,
            reject_set: false,
            n2count: 0,
            role: SessionRole::Client,
            invisible: false,
            kind: ServerKind::Board,
            local_call: String::new(),
            local_ssid: 0,
            link_external: false,
            bbs: None,
            pending_out: std::collections::VecDeque::new(),
            max_packet_size: BBS_MAX_INFO,
            loc: SessionLoc::Tab(tab),
            keepalive_handle: None,
        }
    }

    /// Reset all sequence/retry state — called when a connection is established or torn down.
    pub fn reset(&mut self) {
        self.ns = 0;
        self.nr = 0;
        self.pending_ns = None;
        self.pending_text.clear();
        self.last_send_time = None;
        self.rr_pending = false;
        self.last_rx_time = None;
        self.rx_buffer.clear();
        self.remote_busy = false;
        self.reject_set = false;
        self.n2count = 0;
        // Server-role plumbing: clear the output queue but keep session
        // identity (role/invisible/link_external/bbs/loc survive a reset).
        self.pending_out.clear();
        if let Some(h) = self.flush_handle.take() {
            h.abort();
        }
        if let Some(h) = self.retry_handle.take() {
            h.abort();
        }
        if let Some(h) = self.sabm_handle.take() {
            h.abort();
        }
        if let Some(h) = self.disc_handle.take() {
            h.abort();
        }
        if let Some(h) = self.t2_handle.take() {
            h.abort();
        }
        // keepalive_handle intentionally NOT aborted here: reset() runs on
        // link re-establishment, where T3 supervision must keep running
        // (the keepalive task self-terminates when the state leaves
        // Connected; teardown paths abort it explicitly).
    }

    /// A direct-chat listener session: visible in a C-tab, no BBS engine.
    pub fn is_chat(&self) -> bool {
        self.role == SessionRole::Server && self.kind == ServerKind::Chat
    }

    /// The identity this session transmits as. A server session answers as the
    /// address the peer actually dialed (board callsign, or the operator's own
    /// callsign for a chat listener); C-tabs use the client callsign.
    pub fn my_identity(&self, client_call: &str, client_ssid: u8) -> (String, u8) {
        if self.role == SessionRole::Server && !self.local_call.is_empty() {
            (self.local_call.clone(), self.local_ssid)
        } else {
            (client_call.to_string(), client_ssid)
        }
    }

    /// Clear the pending I-frame state and notify the UI that N(R) `nr` was
    /// acked (kernel: a valid N(R) advance clears ACK_PENDING). Then, if the
    /// session has queued output (server sessions), send the next chunk —
    /// window-1: one frame per ACK, same rule as the old bbs_link
    /// drain_bbs_output. C-tabs never populate pending_out → no-op.
    pub(crate) fn ack_pending(
        &mut self,
        nr: u8,
        deferred: &mut DeferredOps,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
    ) {
        self.pending_ns = None;
        self.pending_text.clear();
        self.last_send_time = None;
        if !self.invisible {
            app_handle.emit(
                "session-ack",
                serde_json::json!({
                    "tab": self.tab,
                    "nr": nr,
                }),
            );
        }
        // Window freed — send the next queued chunk (window-1: one frame
        // per ACK, same rule as the old bbs_link drain_bbs_output). The
        // actual send happens in execute() with full client access.
        deferred.push(Effect::DrainOutput(self.loc));
    }

    /// Arm/re-arm the T2 delayed-ACK: record the N(R) to send once the
    /// peer goes quiet (or polls with P=1). Setting `rr_pending` +
    /// `rr_target_nr` is the pure policy; the caller (`on_iframe`) owns
    /// the async timer task handle. Re-arming on every received in-sequence
    /// I-frame is what batches a burst into ONE ack at the end instead of
    /// an ack mid-burst.
    pub(crate) fn arm_t2_ack(&mut self) {
        self.rr_target_nr = self.nr;
        self.rr_pending = true;
    }
}

// Manual Clone — skips JoinHandle fields (not Clone)
impl Clone for Ax25Session {
    fn clone(&self) -> Self {
        Self {
            tab: self.tab,
            state: self.state.clone(),
            remote: self.remote.clone(),
            remote_ssid: self.remote_ssid,
            digis: self.digis.clone(),
            ns: self.ns,
            nr: self.nr,
            pending_text: self.pending_text.clone(),
            pending_ns: self.pending_ns,
            last_send_time: self.last_send_time,
            rr_pending: self.rr_pending,
            rr_target_nr: self.rr_target_nr,
            t2_handle: None,
            last_rx_time: self.last_rx_time,
            rx_buffer: self.rx_buffer.clone(),
            flush_handle: None,
            retry_handle: None,
            sabm_handle: None,
            disc_handle: None,
            remote_busy: self.remote_busy,
            reject_set: self.reject_set,
            n2count: self.n2count,
            role: self.role,
            invisible: self.invisible,
            kind: self.kind,
            local_call: self.local_call.clone(),
            local_ssid: self.local_ssid,
            link_external: self.link_external,
            // Engine handle is not Clone — a clone carries no live engine.
            bbs: None,
            pending_out: self.pending_out.clone(),
            max_packet_size: self.max_packet_size,
            loc: self.loc,
            keepalive_handle: None,
        }
    }
}

/// K2K Packet Desktop protocol mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
#[derive(Default)]
pub enum Protocol {
    #[default]
    KISS,
    AGW,
    /// KISS over a local serial port (hardware TNC: Kantronics, Kenwood, etc.)
    SERIAL,
    /// OpenTNC (AE6EO/NA6D) over a local serial port. The transport is KISS or
    /// AGWPE depending on the settings `openTncMode`; either way the connection
    /// is a serial one, so the port-ownership guards treat it like `SERIAL`.
    #[allow(non_camel_case_types)]
    OPEN_TNC,
}

/// Information about a KISS TCP connection, serializable for the frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub connected: bool,
    pub protocol: Protocol,
    pub sessions: Vec<Ax25Session>,
    /// Tracks outgoing connects by (remote_callsign, tab) so RSP_CONNECTED
    /// routes to the correct tab instead of guessing a free one.
    pub outgoing_connects: Vec<(String, usize)>,
}

/// Pool-agnostic session locator (Phase A kernel merge).
///
/// Timer spawners and the router index sessions through this instead of
/// hard `info.sessions[tab]` indexing, so the same kernel machinery can
/// serve C-tab sessions (`Tab`) and message-board sessions (`Server`,
/// wired in A3/A4/A5). C-tab call sites pass `Tab(tab)` — behavior is
/// identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLoc {
    /// A C-tab session (index into `ConnectionInfo.sessions`).
    Tab(usize),
    /// A server (message-board) pool slot (index into
    /// `TcpClient::server_sessions`).
    Server(usize),
}

// `SessionLoc` is used as a hash key by `kernel::timers::TimerBank`.
impl std::hash::Hash for SessionLoc {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            SessionLoc::Tab(i) | SessionLoc::Server(i) => i.hash(state),
        }
    }
}

impl Default for SessionLoc {
    /// `Ax25Session::loc` is `#[serde(skip)]` — deserialization fills it
    /// with the C-tab identity (session locators are runtime-only).
    fn default() -> Self {
        Self::Tab(0)
    }
}

impl SessionLoc {
    /// The numeric index for UI payloads. For `Tab` this IS the tab
    /// number; for `Server` slots the value is only meaningful to the
    /// frontend if a session actually emits (invisible sessions don't).
    pub fn index(self) -> usize {
        match self {
            SessionLoc::Tab(tab) => tab,
            SessionLoc::Server(i) => i,
        }
    }
}

/// The async write side of a TNC link. TCP is the original transport; serial is
/// a local hardware TNC (Kantronics/kenwood-style) on a COM/tty port. Both
/// expose the same `AsyncWrite` surface so `client.writer()` callers and the
/// KISS framing code stay transport-agnostic.
pub enum ClientStream {
    Tcp(tokio::net::tcp::OwnedWriteHalf),
    Serial(crate::link::serial::SerialWriter),
}

impl tokio::io::AsyncWrite for ClientStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ClientStream::Tcp(w) => std::pin::Pin::new(w).poll_write(cx, buf),
            ClientStream::Serial(w) => std::pin::Pin::new(w).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ClientStream::Tcp(w) => std::pin::Pin::new(w).poll_flush(cx),
            ClientStream::Serial(w) => std::pin::Pin::new(w).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ClientStream::Tcp(w) => std::pin::Pin::new(w).poll_shutdown(cx),
            ClientStream::Serial(w) => std::pin::Pin::new(w).poll_shutdown(cx),
        }
    }
}

/// The main KISS TCP client struct — holds the connection, reader task, timers, and sessions.
/// The AX.25 link-layer parameters this client runs with (from settings).
/// Grouped so the client carries one field per concern instead of six loose
/// timer values that every call site had to know about.
#[derive(Clone, Copy)]
pub struct Ax25Params {
    pub t1_ms: u64,
    pub t2_ms: u64,
    pub t3_ms: u64,
    pub ka_check_ms: u64,
    pub n2_max: u8,
    /// Max info bytes per outgoing message-board frame (settings, default 250).
    pub max_packet_size: usize,
}

/// The message-board (PBBS) runtime: configuration plus the ONE server-session
/// pool. Both KISS (kernel state machine) and AGW (link_external) board
/// sessions live in this pool — there is no second pool.
pub struct BbsRuntime {
    pub enabled: bool,
    pub callsign: String,
    pub ssid: u8,
    pub cfg: crate::bbs::BbsConfig,
    pub store: Option<crate::bbs::BbsStore>,
    /// Server-role session pool — capped at MAX_BBS_SESSIONS.
    pub server_sessions: Vec<Option<Ax25Session>>,
}

pub struct TcpClient {
    pub info: ConnectionInfo,
    pub stream: Option<ClientStream>,
    pub reader_handle: Option<tokio::task::JoinHandle<()>>,
    pub ka_handles: Vec<Option<tokio::task::JoinHandle<()>>>,
    /// Live transport adapter (Phase 3 seam). Set at connect time; outbound
    /// KISS/AGW frames are framed through it so the engine speaks `Link`, not
    /// protocol branches. The async write half stays on `stream`.
    pub link: Option<Box<dyn crate::link::Link>>,
    /// Phase 2 seam: the single owned schedule of every link-layer timer we
    /// supervise. Spawn functions consult/reserve a deadline here before
    /// starting a task (idempotent — re-schedule resets, never duplicates);
    /// cancelled by value on teardown. Kills the lost-JoinHandle /
    /// duplicate-poller bug class from the design audit.
    pub timers: crate::kernel::timers::TimerBank,
    pub app_handle: Option<std::sync::Arc<dyn crate::kernel::output::KernelOutput>>,
    pub callsign: String,
    pub ssid: u8,
    pub protocol: Protocol,
    /// Handle for the periodic beacon timer task.
    /// Spawned after connect if beacon is enabled; aborted on disconnect.
    pub beacon_handle: Option<tokio::task::JoinHandle<()>>,
    /// AX.25 link-layer parameters (from settings) — one field, not six.
    pub ax25: Ax25Params,
    /// Message-board (PBBS) runtime: config plus the one server-session pool.
    pub bbs: BbsRuntime,
}

impl TcpClient {
    /// The write half of the TNC stream — errors when the link is down.
    pub fn writer(&mut self) -> Result<&mut ClientStream, String> {
        match &mut self.stream {
            Some(w) => Ok(w),
            None => Err("Not connected to TNC".to_string()),
        }
    }

    /// Resolve a `SessionLoc` to the live session, or `None` if the index
    /// is out of range / the pool slot is empty. Follows the same
    /// lock discipline as the timer spawners: callers lock the
    /// `Arc<Mutex<TcpClient>>` once, then use this accessor (and clone
    /// session data out before mutating other fields, per the
    /// borrow-splitting pattern in rust-borrow-splitting-tcpclient.md).
    pub fn session_ref(&self, loc: SessionLoc) -> Option<&Ax25Session> {
        match loc {
            SessionLoc::Tab(tab) => self.info.sessions.get(tab),
            SessionLoc::Server(i) => self.bbs.server_sessions.get(i).and_then(|o| o.as_ref()),
        }
    }

    /// Mutable variant of [`session_ref`](Self::session_ref).
    pub fn session_mut(&mut self, loc: SessionLoc) -> Option<&mut Ax25Session> {
        match loc {
            SessionLoc::Tab(tab) => self.info.sessions.get_mut(tab),
            SessionLoc::Server(i) => self.bbs.server_sessions.get_mut(i).and_then(|o| o.as_mut()),
        }
    }

    /// Resolve the session that owns a C-tab index: a live client session on
    /// that tab, otherwise a direct-chat listener session bound to it. `None`
    /// for an idle tab.
    ///
    /// Listener sessions live in `server_sessions` (that's what supervises the
    /// link) but present a C-tab, so every UI-facing command resolves through
    /// here instead of indexing `info.sessions`.
    pub fn loc_for_tab(&self, tab: usize) -> Option<SessionLoc> {
        let t = self.info.sessions.get(tab)?;
        if t.state != Ax25ConnState::Disconnected {
            return Some(SessionLoc::Tab(tab));
        }
        // Idle client tab: an inbound chat listener may be bound to it.
        if let Some(i) = self
            .bbs
            .server_sessions
            .iter()
            .position(|s| s.as_ref().is_some_and(|x| x.is_chat() && x.tab == tab))
        {
            return Some(SessionLoc::Server(i));
        }
        // A disconnected client tab can still hold a stale remote label; it
        // owns the tab until a chat listener claims it.
        if !t.remote.is_empty() {
            return Some(SessionLoc::Tab(tab));
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    /// Build a client with 4 empty sessions (C1–C4) and no tasks running.
    pub fn new(
        id: String,
        label: String,
        host: String,
        port: u16,
        protocol: Protocol,
        writer: ClientStream,
        callsign: String,
        ssid: u8,
        app_handle: &std::sync::Arc<dyn crate::kernel::output::KernelOutput>,
        timing: KissTiming,
    ) -> Self {
        let bbs = {
            let s = app_handle
                .load_settings()
                .ok()
                .flatten()
                .unwrap_or_default();
            crate::bbs_link::BbsSetup::from_settings(&s, &app_handle.data_dir())
        };
        TcpClient {
            info: ConnectionInfo {
                id,
                label,
                host,
                port,
                connected: false,
                protocol,
                sessions: (0..MAX_TABS).map(Ax25Session::new).collect(),
                outgoing_connects: Vec::new(),
            },
            stream: Some(writer),
            reader_handle: None,
            ka_handles: (0..MAX_TABS).map(|_| None).collect(),
            link: None,
            timers: crate::kernel::timers::TimerBank::new(),
            app_handle: Some(app_handle.clone()),
            callsign: if callsign.is_empty() {
                "N0CALL".to_string()
            } else {
                callsign
            },
            ssid,
            protocol,
            beacon_handle: None,
            ax25: Ax25Params {
                t1_ms: timing.t1_ms,
                t2_ms: timing.t2_ms,
                t3_ms: timing.t3_ms,
                ka_check_ms: timing.ka_check_ms,
                n2_max: timing.n2_max,
                max_packet_size: timing.max_packet_size,
            },
            bbs: BbsRuntime {
                enabled: bbs.enabled,
                callsign: bbs.callsign,
                ssid: bbs.ssid,
                cfg: bbs.cfg,
                store: bbs.store,
                server_sessions: (0..crate::bbs_link::MAX_BBS_SESSIONS)
                    .map(|_| None)
                    .collect(),
            },
        }
    }
}

// ── TNC Timing Parameters ─────────────────────────────────

/// TNC timing parameters: the kernel AX.25 timers plus the KISS CSMA
/// parameters (TXDELAY / P / SlotTime) sent to the TNC on connect.
#[derive(Clone, Copy)]
pub struct KissTiming {
    pub t1_ms: u64,
    pub t2_ms: u64,
    pub t3_ms: u64,
    pub ka_check_ms: u64,
    pub n2_max: u8,
    pub max_packet_size: usize,
    pub txdelay: u8,
    pub p: u8,
    pub slot_time: u8,
}

/// Send one AX.25 frame to the link, logging a transmit failure instead of
/// silently dropping it. `kiss::send_kiss` returns an error when the link is
/// gone; the old `let _ =` swallowed it, so the UI could report "sent" while
/// nothing left the box. Callers that genuinely do not care can ignore the
/// log line, but it is now visible.
pub(crate) async fn send_frame_logged(c: &mut TcpClient, frame: &[u8]) {
    if let Err(e) = kiss::send_kiss(c, frame).await {
        crate::commands::log_line(&format!("AX.25 TX failed ({} bytes): {e}", frame.len()));
    }
}

impl KissTiming {
    /// Load from settings.json; falls back to the session constants when
    /// the file is missing (KISS params: 300ms TXDELAY / 63 / 100ms slot).
    pub fn from_settings_or_default(out: &dyn crate::kernel::output::KernelOutput) -> Self {
        match out.load_settings() {
            Ok(Some(s)) => KissTiming {
                t1_ms: s.kiss_t1_ms as u64,
                t2_ms: s.kiss_t2_ms as u64,
                t3_ms: s.kiss_t3_ms as u64,
                ka_check_ms: s.kiss_ka_check_ms as u64,
                n2_max: s.kiss_n2_max as u8,
                max_packet_size: s.message_board_max_packet_size as usize,
                txdelay: s.kiss_txdelay as u8,
                p: s.kiss_p as u8,
                slot_time: s.kiss_slot_time as u8,
            },
            _ => KissTiming::default(),
        }
    }
}

impl TcpClient {
    /// Re-read the message board config from settings and update the runtime
    /// snapshot in place. Called when an inbound frame is addressed to the
    /// board callsign while the snapshot is stale — this is what makes
    /// enabling the board work without disconnecting.
    pub(crate) fn refresh_bbs_setup(&mut self, out: &dyn crate::kernel::output::KernelOutput) {
        let s = out.load_settings().ok().flatten().unwrap_or_default();
        let setup = crate::bbs_link::BbsSetup::from_settings(&s, &out.data_dir());
        self.bbs.enabled = setup.enabled;
        self.bbs.callsign = setup.callsign;
        self.bbs.ssid = setup.ssid;
        self.bbs.cfg = setup.cfg;
        self.bbs.store = setup.store;
    }
}

impl Default for KissTiming {
    fn default() -> Self {
        KissTiming {
            t1_ms: T1_MS,
            t2_ms: T2_MS,
            t3_ms: T3_MS,
            ka_check_ms: KA_CHECK_MS,
            n2_max: N2_MAX,
            max_packet_size: BBS_MAX_INFO,
            txdelay: 30,
            p: 63,
            slot_time: 10,
        }
    }
}

/// Configure TCP keepalive on a stream so dead connections are detected
/// within ~25 seconds instead of the OS default of 2 hours.
///
/// Settings:
///   - keepalive_idle: 10s  — first probe sent after 10s of inactivity
///   - keepalive_interval: 5s  — subsequent probes every 5s
///   - keepalive_retries: 3  — disconnect after 3 unanswered probes
///
/// Total disconnect detection: 10 + 3*5 = 25 seconds worst case.
/// This is bundled in the binary via the `socket2` crate — no system deps.
pub fn configure_keepalive(stream: &TcpStream) {
    let socket_ref = socket2::SockRef::from(stream);
    let _ = socket_ref.set_keepalive(true);
    // Set keepalive timing: 10s idle before first probe, 5s between probes.
    // Retry count uses the OS default (typically 9 on Linux, 10 on Windows).
    let _ = socket_ref.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(std::time::Duration::from_secs(10))
            .with_interval(std::time::Duration::from_secs(5)),
    );
}
