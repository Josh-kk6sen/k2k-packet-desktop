// K2K Packet Desktop — app core: DOM handles, shared state, small primitives.
//
// Every app module imports the SAME `state` object. Reassignments are visible
// to all importers immediately, which plain ESM live bindings do not allow for
// a `let` owned by another module.


// ── Element handles (same ids as index.html) ──
export const $ = (sel) => document.querySelector(sel);
export const $$ = (sel) => document.querySelectorAll(sel);

export const hostEl = $("#host");
export const portEl = $("#port");
export const connectBtn = $("#connect-btn");
export const fullscreenBtn = $("#fullscreen-btn");
export const connStatus = $("#conn-status");
export const modeTabs = $$(".mode-tab");
export const leftMsgs = $("#left-msgs");
export const viaInput = $("#via-input");
export const composeIn = $("#compose-in");
export const sendBtn = $("#send-btn");
export const unprotoData = $("#unproto-data");
export const uCount = $("#u-count");
export const uClear = $("#u-clear");
export const unprotoTo = $("#unproto-to");
export const unprotoVia = $("#unproto-via");
export const unprotoMsg = $("#unproto-msg");
export const unprotoSend = $("#unproto-send");
export const unprotoStatus = $("#unproto-status");
export const divider = $("#divider");
export const settingsOverlay = $("#settings-overlay");
export const settingsBtn = $("#settings-btn");

// Wall-clock stamp as HH:MM or HH:MM:SS, 24-hour, zero-padded. Built from
// getHours/getMinutes rather than toLocaleTimeString: the locale formatter is
// free to return "07:47 AM" depending on the host's ICU data, and a transcript
// that mixes "07:47 AM" with "04:02:50" is unreadable. The backend stamps
// events with the same shape, so replayed and live lines line up.
export function clockStr(withSeconds = false) {
  const d = new Date();
  const p = (n) => String(n).padStart(2, "0");
  const hhmm = `${p(d.getHours())}:${p(d.getMinutes())}`;
  return withSeconds ? `${hhmm}:${p(d.getSeconds())}` : hhmm;
}

// HTML-escape a string for use as innerHTML text.
export const esc = (t) => {
  const e = document.createElement("div");
  return (e.textContent = t), e.innerHTML;
};

// ── State ──
// One mutable state object shared by every app module. Modules import it and
// read/write its properties; a reassignment (state.conn = null) is visible to
// every importer immediately, which plain ESM live bindings would not allow
// for a `let` in another module.
export const TAB_COUNT = 4;
export const state = {
  tabs: Array.from({ length: TAB_COUNT }, (_, i) => ({ id: `tab-${i}`, msgs: [], connId: null, remote: "", digis: [], state: "disconnected", lastSentText: null })),
  activeTab: 0,          // current tab index
  unprotoCount: 0,       // rendered unproto entries
  conn: null,            // current TNC connection {id, host, port, cx}
  settings: { theme: "dark", deduplicatePackets: false, simpleUnproto: false },
  rawKissEntries: [],    // raw-KISS display entries
  unprotoFrames: [],     // all received unproto frames (display model)
  connecting: false,     // single-flight guard for Connect
  agwRegTimer: null,     // AGWPE registration watchdog timer
  retryTimer: null,      // retry/ACK indicator timer
  winStateTimer: null,   // window-state save debounce timer
  dragging: false,       // divider drag in progress
  unprotoToSaveTimer: null,
  unprotoViaSaveTimer: null,
  viaClickDown: null,
  viaClickHadSelection: false,
};

export const DEFAULT_SETTINGS = {
  callsign: "", host: "", port: 8001, autoConnect: true,
  kissP: 63, kissSlotTime: 10, kissTxdelay: 30, kissT1Ms: 1e4, kissT2Ms: 1e3,
  kissT3Ms: 3e5, kissKaCheckMs: 6e4, kissN2Max: 5,
  messageBoardEnabled: false, messageBoardCallsign: "", messageBoardSsid: 1,
  messageBoardSysops: "", messageBoardPrivacy: false,
  messageBoardPublicAliases: "ALL", messageBoardMaxPacketSize: 250,
  soundConnect: "ding", soundBell: "double", soundVolume: 70,
  showEndpointBadge: true,
  theme: "dark", maxLines: 500,
  beaconEnabled: false, beacon: "", beaconInterval: 240, beaconDest: "BEACON", beaconVia: "",
  appFontSize: 18, connFontSize: -2, unprotoFontSize: -2,
  rawKissDisplay: false, debugTxEnabled: true, deduplicatePackets: false,
  simpleUnproto: false, onlyUnproto: false, hideVia: false,
  unprotoIgnoredDestinations: "NODES BEACON ID", unprotoTo: "", unprotoVia: "",
  protocol: "AGWPE", openTncMode: "AGWPE",
};

// phash — simple string hash used for unproto dedup.
export function phash(s) {
  let h = 0;
  for (let i = 0; i < s.length; i++) {
    h = (h << 5) - h + s.charCodeAt(i);
    h = h & h;
  }
  return h;
}

// ── Status dot (conn-status element) ──
export function setConnStatus(state, text) {
  connStatus.className = state;
  const cls = state.replace("connected", "green").replace("failed", "red").replace("connecting", "gray").replace("idle", "gray");
  connStatus.innerHTML = `<span class="dot ${cls}"></span> ${text}`;
}

// Current protocol helper: does the connection speak AGWPE?
// OpenTNC in AGWPE mode speaks AGWPE too, so it must take the AGW send paths
// (`agw_send_ui`/`agw_send_data`), not the KISS ones — otherwise a send injects
// KISS bytes into the AGWPE stream.
export const isAgw = () => {
  const proto = state.conn && state.conn.proto ? state.conn.proto : state.settings.protocol;
  if (proto === "OPENTNC") {
    const mode = (state.conn && state.conn.openMode) || state.settings.openTncMode || "AGWPE";
    return mode === "AGWPE";
  }
  return proto === "AGWPE";
};
// KISS or OpenTNC to a hardware TNC on a local serial port. The LIVE connection
// decides while one exists: the protocol dropdown can be changed mid-session,
// and then the console button / confirm wording described a transport the app
// was not actually using.
const SERIAL_PROTOS = ["KISS-SERIAL", "OPENTNC"];
export const isSerial = () =>
  SERIAL_PROTOS.indexOf(state.conn && state.conn.proto ? state.conn.proto : state.settings.protocol) !== -1;
// The OpenTNC protocol entry (serial; transport mode chosen under it).
export const isOpenTnc = () =>
  (state.conn && state.conn.proto ? state.conn.proto : state.settings.protocol) === "OPENTNC";
export const connCmd = (kiss, agw) => (isAgw() ? agw : kiss);
