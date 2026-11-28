// K2K Packet Desktop — core app runtime (connect, command line, unproto
// monitor, session tabs, settings, raw-KISS display).
//
// Framework 3 Phase B: a faithful, readable port of the app logic that used to
// live inside the opaque shipped bundle (public/assets/index-DkQAlvay.js), which
// bundled the Tauri v2 JS API plus ~450 lines of app code. Here the Tauri API
// comes from the real @tauri-apps/api package (already a dependency) and the
// app logic is written out in readable, named functions.
//
// IMPORTANT (Phase C contract): this module registers the rendering event
// listeners (unproto-frame, tnc-*, session-*, ui-sent, session-retry,
// session-ack). index.html loads ONLY this module tree — the old shipped
// bundle is no longer loaded, so frames render exactly once. If the shipped
// bundle is ever reintroduced it must NOT co-load with this module, or
// frames will render twice.

import { invoke, listen, isWeb } from "./transport.js";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { playSound, initSound } from "./sound.js";

// ── Element handles (same ids as index.html) ──
const $ = (sel) => document.querySelector(sel);
const $$ = (sel) => document.querySelectorAll(sel);

const hostEl = $("#host");
const portEl = $("#port");
const connectBtn = $("#connect-btn");
const fullscreenBtn = $("#fullscreen-btn");
const connStatus = $("#conn-status");
const modeTabs = $$(".mode-tab");
const leftMsgs = $("#left-msgs");
const viaInput = $("#via-input");
const composeIn = $("#compose-in");
const sendBtn = $("#send-btn");
const unprotoData = $("#unproto-data");
const uCount = $("#u-count");
const uClear = $("#u-clear");
const unprotoTo = $("#unproto-to");
const unprotoVia = $("#unproto-via");
const unprotoMsg = $("#unproto-msg");
const unprotoSend = $("#unproto-send");
const unprotoStatus = $("#unproto-status");
const divider = $("#divider");
const settingsOverlay = $("#settings-overlay");
const settingsBtn = $("#settings-btn");

// HTML-escape a string for use as innerHTML text.
const esc = (t) => {
  const e = document.createElement("div");
  return (e.textContent = t), e.innerHTML;
};

// ── State ──
const TAB_COUNT = 4;
const tabs = Array.from({ length: TAB_COUNT }, (_, i) => ({ id: `tab-${i}`, msgs: [], connId: null, remote: "", digis: [], state: "disconnected", lastSentText: null }));
let activeTab = 0;          // current tab index
let unprotoCount = 0;       // rendered unproto entries
let conn = null;            // current TNC connection {id, host, port, cx}
let settings = { theme: "dark", deduplicatePackets: false, simpleUnproto: false };
let rawKissEntries = [];    // raw-KISS display entries
const unprotoFrames = [];    // all received unproto frames (display model)

const DEFAULT_SETTINGS = {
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
};

// phash — simple string hash used for unproto dedup.
function phash(s) {
  let h = 0;
  for (let i = 0; i < s.length; i++) {
    h = (h << 5) - h + s.charCodeAt(i);
    h = h & h;
  }
  return h;
}

// ── Status dot (conn-status element) ──
function setConnStatus(state, text) {
  connStatus.className = state;
  const cls = state.replace("connected", "green").replace("failed", "red").replace("connecting", "gray").replace("idle", "gray");
  connStatus.innerHTML = `<span class="dot ${cls}"></span> ${text}`;
}

// Current protocol helper: does the connection use AGWPE?
const isAgw = () => settings.protocol === "AGWPE";
// KISS to a hardware TNC on a local serial port (Kantronics, Kenwood, …).
// The LIVE connection decides while one exists: the protocol dropdown can be
// changed mid-session, and then the console button / confirm wording described
// a transport the app was not actually using.
const isSerial = () =>
  conn && conn.proto ? conn.proto === "KISS-SERIAL" : settings.protocol === "KISS-SERIAL";
const connCmd = (kiss, agw) => (isAgw() ? agw : kiss);

// ── Left panel / session tab rendering ──
function applyRawKissVisibility() {
  const raw = settings.rawKissDisplay;
  modeTabs.forEach((e) => (e.style.display = raw ? "none" : ""));
  $("#via-area").style.display = raw ? "none" : "";
  $("#compose").style.display = raw ? "none" : "";
}

function renderTab(tabIndex) {
  applyRawKissVisibility();
  if (settings.rawKissDisplay) {
    leftMsgs.innerHTML = "";
    if (rawKissEntries.length === 0) {
      leftMsgs.innerHTML = '<div class="left-msg sys">Raw KISS mode enabled. Displaying full raw frames.</div>';
    } else {
      rawKissEntries.forEach((n) => {
        const el = document.createElement("div");
        el.className = "left-msg raw" + (n.isSent ? " sent" : "");
        el.innerHTML = `<div class="t">${esc(n.ts)}</div><div class="decoded">${esc(n.header)}</div><div class="hex">${esc(n.hex)}</div>`;
        leftMsgs.appendChild(el);
      });
    }
    leftMsgs.scrollTop = leftMsgs.scrollHeight;
    return;
  }
  leftMsgs.innerHTML = "";
  const t = tabs[tabIndex];
  if (!t || !t.msgs.length) {
    const msg = t.state === "connected" ? `Connected to ${t.remote}. Type a message.` : t.state === "connecting" ? "Connecting..." : ":c CALLSIGN to connect";
    leftMsgs.innerHTML = `<div class="left-msg sys">${msg}</div>`;
    return;
  }
  t.msgs.forEach((n) => {
    const el = document.createElement("div");
    el.className = "left-msg " + n.dir;
    el.style.whiteSpace = "pre-wrap";
    el.textContent = n.text;
    leftMsgs.appendChild(el);
  });
  leftMsgs.scrollTop = leftMsgs.scrollHeight;
}

// push a message into a tab's transcript
function tabMsg(tabIdx, dir, text) {
  const t = tabs[tabIdx];
  if (!t) return;
  t.msgs.push({
    dir: dir,
    text: text,
    ts: new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }),
  });
  if (tabIdx === activeTab) renderTab(tabIdx);
}

// Format a station as CALL-SSID (SSID 0 shows as a bare callsign, the AX.25
// display convention). Used everywhere a station is labelled in the UI.
function fmtCall(base, ssid) {
  const n = Number(ssid);
  return base && n > 0 ? `${base}-${n}` : base || "";
}

// refresh the tab-bar state dots + labels
function refreshTabBar() {
  modeTabs.forEach((t, e) => {
    const st = tabs[e].state;
    const dot = t.querySelector(".conn-dot");
    const label = t.querySelector(".remote-label");
    dot.className = "conn-dot " + (st === "connected" ? "green" : st === "connecting" ? "yellow" : "gray");
    // The label is the station we are talking TO. The digipeater path is
    // context, not identity — it belongs in the tooltip, never in place of
    // the destination (a via-path connect used to read "- KBANN").
    label.textContent = st === "connected" ? " - " + tabs[e].remote : "";
    t.title =
      st === "connected" && tabs[e].digis && tabs[e].digis.length
        ? `${tabs[e].remote} via ${tabs[e].digis.join(" ")}`
        : "";
  });
}

// Flash a tab to signal activity on a tab the operator isn't looking at.
function flashTab(tabIdx) {
  const el = modeTabs[tabIdx];
  if (!el) return;
  el.classList.remove("tab-flash");
  void el.offsetWidth; // restart the animation
  el.classList.add("tab-flash");
  setTimeout(() => el.classList.remove("tab-flash"), 2400);
}

// ── Connect button label + fixed width ──
// The label cycles Connect → Connecting → Disconnect. The button (and the
// topbar column it sits in) must NOT resize when the label length changes, so
// measure the LONGEST label once per font change and pin the width to it.
const CONNECT_BTN_LABELS = ["Connecting", "Disconnect", "Connect"];
function sizeConnectBtn() {
  const probe = document.createElement("span");
  probe.style.cssText = "position:absolute;visibility:hidden;white-space:nowrap;font:inherit";
  connectBtn.appendChild(probe);
  let w = 0;
  for (const label of CONNECT_BTN_LABELS) {
    probe.textContent = label;
    w = Math.max(w, probe.getBoundingClientRect().width);
  }
  probe.remove();
  const cs = getComputedStyle(connectBtn);
  const pad = (parseFloat(cs.paddingLeft) || 0) + (parseFloat(cs.paddingRight) || 0);
  connectBtn.style.width = Math.ceil(w + pad) + "px";
}
function setConnectBtn(label, cls) {
  connectBtn.textContent = label;
  connectBtn.className = cls || "";
}

// ── Top-bar endpoint badge ──
// Protocol on top, the endpoint it is actually talking to underneath (serial
// device path, or IP:port). A live connection wins over the saved settings, so
// an adopted backend link shows what is really open. Hidden entirely when the
// Settings toggle is off.
const PROTOCOL_LABELS = {
  AGWPE: "TCP AGWPE",
  KISS: "TCP KISS",
  "KISS-SERIAL": "Serial KISS",
};
function renderEndpointBadge() {
  const badge = document.getElementById("endpoint-badge");
  if (!badge) return;
  if (settings.showEndpointBadge === false) {
    badge.classList.add("hidden");
    return;
  }
  badge.classList.remove("hidden");
  const proto = conn && conn.proto ? conn.proto : settings.protocol;
  const serial = proto === "KISS-SERIAL";
  const device = conn && conn.host ? conn.host : (settings.serialPort || "").trim();
  const host = conn && conn.host ? conn.host : (settings.host || "").trim();
  const port = conn && conn.port ? conn.port : Number(settings.port) || 0;
  const protoEl = document.getElementById("endpoint-proto");
  const addrEl = document.getElementById("endpoint-addr");
  if (protoEl) protoEl.textContent = PROTOCOL_LABELS[proto] || proto || "—";
  if (addrEl) {
    addrEl.textContent = serial
      ? device || "—"
      : host
        ? host + ":" + port
        : "—";
    addrEl.title = serial
      ? device + " @ " + (Number(settings.baud) || 9600) + " baud"
      : host + ":" + port;
  }
  badge.title = (conn ? "Connected — " : "Configured — ") +
    (serial ? device : host + ":" + port);
}

// ── Connect / disconnect ──
async function disconnectTnc() {
  if (!conn) return;
  // Ask the backend to take down whatever link is up, NOT a cached id. The
  // page is a viewer: if the supervisor re-dialled after a reader failure, the
  // backend's id has changed and an id-addressed disconnect fails with
  // "Connection not found" — the old code swallowed that and showed
  // "Disconnected" while the service kept the TNC link open.
  let closeErr = null;
  try {
    await invoke("disconnect_link");
  } catch (e) {
    closeErr = String(e && e.message ? e.message : e);
  }
  // Confirm against the backend instead of trusting the click. If a link is
  // still up, say so and leave the button on Disconnect — a UI that claims to
  // be disconnected while the TNC is still keyed is worse than an error.
  let stillUp = false;
  try {
    const st = await backendState();
    stillUp = !!(st && st.connections && st.connections.some((c) => c.connected));
  } catch (e) {}
  if (stillUp) {
    tabMsg(activeTab, "sys",
      "Disconnect FAILED — the service still holds the TNC link" +
      (closeErr ? " (" + closeErr + ")" : "") + ". The link is still up.");
    setConnStatus("connected", "Connected");
    setConnectBtn("Disconnect", "disconnect");
    return;
  }
  // The backend's tnc-disconnected event carries the message for the monitor,
  // so the transcript line is written once, in one place. Guard the cleanup:
  // that event may have already arrived and nulled `conn`.
  if (conn) conn.cx = false;
  conn = null;
  clearTimeout(agwRegTimer);
  renderEndpointBadge();
  setConnStatus("idle", "Disconnected");
  sendBtn.disabled = true;
  unprotoSend.disabled = true;
  setConnectBtn("Connect");
  hostEl.disabled = false;
  portEl.disabled = false;
  for (let i = 0; i < TAB_COUNT; i++) { tabs[i].state = "disconnected"; tabs[i].remote = ""; }
  refreshTabBar();
}

// Backend-driven link loss (or a link the server closed under us): update the
// UI only. Deliberately does NOT invoke a disconnect command.
function renderLinkDown(message) {
  conn = null;
  clearTimeout(agwRegTimer);
  renderEndpointBadge();
  setConnStatus("idle", "Disconnected");
  sendBtn.disabled = true;
  unprotoSend.disabled = true;
  setConnectBtn("Connect");
  hostEl.disabled = false;
  portEl.disabled = false;
  for (let i = 0; i < TAB_COUNT; i++) {
    tabs[i].state = "disconnected";
    tabs[i].remote = "";
  }
  refreshTabBar();
  if (message) tabMsg(activeTab, "sys", message);
}

// tnc-console.js is a separate module: it needs to know whether a live
// connection already owns the serial port, and needs the same teardown the
// Disconnect button uses (kiss_disconnect also takes the TNC out of KISS).
// The console module also needs the configured target (it must work when the
// Settings modal has never been opened, where its inputs are still empty) and a
// way to write to the visible session log.
window.k2kSerialTarget = function () {
  return {
    device: (settings.serialPort || "").trim(),
    baud: Number(settings.baud) || 9600,
    initKiss: settings.tncInitKiss !== false,
  };
};
window.k2kLogSystem = function (text) { tabMsg(activeTab, "sys", text); };
// Switching back to a TCP transport must restore the IP the user had, not
// whatever the serial widgets last displayed.
window.k2kSavedEndpoint = function () {
  return {
    protocol: settings.protocol || "",
    host: (settings.host || "").trim(),
    port: Number(settings.port) || 0,
  };
};

window.k2kSerialSession = {
  // Only a serial session holds the port; a socket session must not block the console.
  isConnected: function () { return !!conn && isSerial(); },
  // Read the saved setting, not the checkbox: the widget only reflects it once
  // Settings has populated, and its HTML default is not the user's choice.
  inKiss: function () {
    return !!conn && isSerial() && settings.tncInitKiss !== false;
  },
  disconnect: disconnectTnc,
};

async function connectTnc() {
  const serial = isSerial();
  const hostv = serial ? (settings.serialPort || "").trim() : hostEl.value.trim() || "";
  const portv = serial
    ? Number(settings.baud) || 9600
    : parseInt(portEl.value) || 8001;
  const callsign = (settings.callsign || "").trim();
  // Nothing to connect with (fresh install, or a cleared field): open Settings
  // and focus the first missing field. This check must come BEFORE the
  // individual host/callsign checks — on a fresh install both are empty, and
  // checking host first swallowed the callsign path entirely.
  if (!callsign || !hostv) {
    settingsBtn.click();
    const focusId = !callsign ? "set-call" : serial ? "set-serial-port" : "set-host";
    setTimeout(() => {
      const el = document.getElementById(focusId);
      if (el) el.focus();
    }, 100);
    return;
  }
  // Never dial over a live link: the backend owns it. Ask the server whether
  // it already holds THIS endpoint (TCP host:port or serial device path) and
  // adopt that instead of tearing it down and re-opening it.
  if (await adoptExistingConnection(serial ? { device: hostv } : { host: hostv, port: Number(portv) })) return;
  const parts = callsign.split("-");
  const base = parts[0];
  const ssid = parseInt(parts[1]) || 0;
  setConnStatus("connecting", "Connecting...");
  // Immediate visual feedback: the backend connect can block for the full TCP
  // timeout (os error 10060) when the TNC is silent, so flip the button now.
  setConnectBtn("Connecting", "connecting");
  try {
    const id = `c-${Date.now()}`;
    conn = {
      id,
      host: hostv,
      port: portv,
      cx: false,
      proto: serial ? "KISS-SERIAL" : settings.protocol,
      enteredKiss: serial && settings.tncInitKiss !== false,
    };
    if (serial) {
      // Hardware TNC on a serial port: the backend opens the device, runs the
      // INTFACE KISS/RESET setup script when the setting is on, then streams
      // KISS over the port exactly like the TCP path does over a socket.
      await invoke("connect_serial", {
        id,
        label: base,
        device: hostv,
        baud: Number(portv) || 9600,
        callsign: base,
        ssid,
        enterKiss: settings.tncInitKiss !== false,
      });
    } else {
      await invoke(connCmd("kiss_connect", "agw_connect"), { id, label: base, host: hostv, port: portv, callsign: base, ssid });
    }
    conn.cx = true;
    renderEndpointBadge();
    setConnStatus("connected", "Connected");
    sendBtn.disabled = false;
    unprotoSend.disabled = false;
    setConnectBtn("Disconnect", "disconnect");
    if (serial) {
      // Mirror the live endpoint in the top bar so the UI shows what is
      // actually open: device path + baud, not a host:port.
      hostEl.value = hostv;
      portEl.value = String(portv);
    }
    hostEl.disabled = true;
    portEl.disabled = true;
    composeIn.focus();
    tabMsg(activeTab, "sys", serial
      ? `TNC connected to ${hostv} at ${portv} baud (KISS)`
      : "TNC connected to " + hostv + ":" + portv);
    if (serial) {
      tabMsg(activeTab, "sys", settings.tncInitKiss !== false
        ? "KISS mode ENABLED — the TNC is a modem only: PBBS, KA-Node, digipeating and beacons are off"
        : "KISS mode NOT set — the app assumed the TNC was already in KISS");
    }
    armAgwRegisterWatch(hostv, portv, callsign);
    // A serial session must NEVER be written into host/port: that is how
    // settings.host became "/dev/ttyUSB0" and port became 9600, which then
    // reappeared as the "IP" when the user switched back to a TCP transport.
    settings.callsign = callsign;
    if (serial) {
      settings.serialPort = hostv;
      settings.baud = Number(portv) || 9600;
    } else {
      settings.host = hostv;
      settings.port = portv;
    }
    try {
      // Lossless merge-save: load the full settings from disk and flip ONLY
      // the fields for this transport (never re-save the module snapshot).
      const savedSettings = await invoke("load_settings");
      if (savedSettings) {
        savedSettings.callsign = callsign;
        if (serial) {
          savedSettings.serialPort = hostv;
          savedSettings.baud = Number(portv) || 9600;
        } else {
          savedSettings.host = hostv;
          savedSettings.port = portv;
        }
        await invoke("save_settings", { settings: savedSettings });
      }
    } catch (e) {}
  } catch (err) {
    setConnStatus("idle", "Disconnected");
    setConnectBtn("Connect");
    // The backend returns a complete sentence naming the address, port and
    // protocol that failed. Show it as-is — no second "Failed:" prefix, no raw
    // "Connection failed: ..." wrapper — and pin it to the button so hovering
    // retells it after the tab scrolls on.
    const msg = String(err && err.message ? err.message : err).replace(/^Error:\s*/, "");
    tabMsg(activeTab, "sys", msg);
    connectBtn.title = msg;
    connectBtn.style.borderColor = "var(--red)";
    setTimeout(() => {
      connectBtn.style.borderColor = "";
      connectBtn.title = "Connect to the TNC";
    }, 5000);
  }
}

// ── AGWPE registration watchdog ──
// KISS is silent by design when the channel is idle, so "no frames for N
// seconds" proves nothing there (that produced false alarms on a perfectly
// working link). Only AGWPE has a handshake we can actually judge: the TNC
// must answer our Register ('X') with RSP_REGISTER_RESULT, which the backend
// reports as a system-message. If that never arrives, the port is probably
// not an AGWPE port.
let agwRegTimer = null;

function armAgwRegisterWatch(host, port, call) {
  clearTimeout(agwRegTimer);
  if (!isAgw()) return;
  agwRegTimer = setTimeout(() => {
    if (!(conn && conn.cx) || !isAgw()) return;
    tabMsg(
      activeTab,
      "sys",
      `Connected to ${host}:${port} (AGWPE), but the TNC never confirmed registering ${call}. If that port is a KISS port, set Protocol to KISS (8001).`
    );
  }, 6000);
}

listen("system-message", (ev) => {
  const text = String((ev.payload && ev.payload.text) || "");
  if (/AGW registered/i.test(text)) clearTimeout(agwRegTimer);
});

// Single-flight guard: a second Connect click must not spawn another backend
// session while the first is still opening.
let connecting = false;

connectBtn.onclick = async () => {
  if (conn && conn.cx) { await disconnectTnc(); return; }
  if (connecting) return;
  connecting = true;
  try { await connectTnc(); }
  finally { connecting = false; }
};

// ── Command line (compose-in) ──
composeIn.onkeydown = (e) => {
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    handleCommand();
  }
  // ArrowUp/ArrowDown history nav is owned by history.js (single source of
  // truth, newest-first). The legacy handlers here ran afterwards and
  // overwrote them with the OLDEST entry — removed deliberately.
};

async function handleCommand() {
  const text = composeIn.value.trim();
  const via = viaInput.value.trim();

  // Empty line = one bare CR (0x0D). On a live connected tab that is a real
  // command, not a no-op: Kantronics KNet nodes only print their prompt after
  // a CR, and a KPC3 node aborts a pending connect when it sees one. The
  // backend's normalize_linpac_text() turns "" into exactly one 0x0D byte, and
  // session-sent renders it as [CR].
  if (!text) {
    if (conn && conn.cx && tabs[activeTab].state === "connected") {
      try {
        await invoke(connCmd("ax25_send_iframe", "agw_send_data"), {
          connId: conn.id,
          tab: activeTab,
          text: "\r",
        });
      } catch (err) {
        tabMsg(activeTab, "sys", "Send failed: " + err);
      }
      composeIn.value = "";
    }
    return;
  }

  // :c CALLSIGN [via ...] — open a connected-mode session
  if (text.match(/^:c /i)) {
    const target = text.slice(3).trim().split(/\s+/)[0];
    if (!target || !conn || !conn.cx) {
      tabMsg(activeTab, "sys", "Not connected to TNC");
      composeIn.value = "";
      return;
    }
    const parts = target.split("-");
    const remoteBase = parts[0].toUpperCase();
    const ssid = (parts.length > 1 && parseInt(parts[1])) || 0;
    tabMsg(activeTab, "sys", `Connecting to ${target}${via ? " via " + via : ""}...`);
    tabs[activeTab].state = "connecting";
    tabs[activeTab].remote = target;
    tabs[activeTab].remoteSsid = ssid;
    tabs[activeTab].digis = via ? via.split(/\s+/).map((k) => k.trim().toUpperCase()).filter(Boolean) : [];
    refreshTabBar();
    try {
      await invoke(connCmd("ax25_connect", "agw_ax25_connect"), { connId: conn.id, tab: activeTab, remote: remoteBase, remoteSsid: ssid, via });
    } catch (err) {
      tabMsg(activeTab, "sys", "Connect failed: " + err);
      tabs[activeTab].state = "disconnected";
      refreshTabBar();
    }
    composeIn.value = "";
    if (window.resetHistoryNav) window.resetHistoryNav("compose-in");
    return;
  }

  // :d — disconnect current session
  if (/^:d$/i.test(text)) {
    if (tabs[activeTab].state === "connected" || tabs[activeTab].state === "connecting") {
      tabMsg(activeTab, "sys", "Disconnecting...");
      try {
        await invoke(connCmd("ax25_disconnect", "agw_disconnect"), { connId: conn.id, tab: activeTab });
      } catch (err) {
        tabMsg(activeTab, "sys", "Disconnect failed: " + err);
      }
      tabs[activeTab].state = "disconnected";
      tabs[activeTab].remote = "";
      refreshTabBar();
    }
    composeIn.value = "";
    return;
  }

  if (!conn || !conn.cx) {
    tabMsg(activeTab, "sys", "Not connected");
    return;
  }
  if (tabs[activeTab].state !== "connected") {
    tabMsg(activeTab, "sys", "Not connected to any station. Use :c CALLSIGN");
    composeIn.value = "";
    return;
  }

  tabs[activeTab].lastSentText = text;
  try {
    await invoke(connCmd("ax25_send_iframe", "agw_send_data"), { connId: conn.id, tab: activeTab, text });
    composeIn.value = "";
  } catch (err) {
    tabMsg(activeTab, "sys", "Send failed: " + err);
  }
}

sendBtn.onclick = () => handleCommand();

// ── Unproto monitor ──
function timeStr() {
  return new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false });
}

function ingestUnproto(src, dst, payload, ts, frameType, radioHeader, rawKiss, sent) {
  if (frameType === "DBG" && settings.debugTxEnabled === false) return;
  const t = ts || timeStr();
  unprotoFrames.push({ src, dst, payload, ts: t, frameType, radioHeader, rawKiss, sent });
  const max = settings.maxLines || 500;
  while (unprotoFrames.length > max) unprotoFrames.shift();
  if (settings.rawKissDisplay && rawKiss) {
    const header = radioHeader ? radioHeader.replace(/^radio:\s*(?:fm\s+)?/, t + " ") : `${t} ${src}${dst ? " to " + dst : ""} ${frameType || ""}`;
    rawKissEntries.push({ ts: t, header, hex: rawKiss, isSent: !!sent });
    while (rawKissEntries.length > max) rawKissEntries.shift();
    renderTab(activeTab);
  }
  renderUnproto();
}

// ── Clickable digi paths (unproto pane) ────────────────────────────────
// Normalize a TNC radio-header path into the app's via-field format:
// "KBETH,KELSO*" -> "KBETH KELSO" (uppercase, comma/space separated,
// has-been-repeated '*' markers dropped).
function normViaPath(raw) {
  return String(raw || "")
    .replace(/^via\s+/i, "")
    .split(/[,\s]+/)
    .map((k) => k.replace(/\*+$/, "").trim().toUpperCase())
    .filter(Boolean)
    .join(" ");
}

// Build the via <span>. Clickable only when a real path was resolved.
// Display text keeps the TNC's original comma form (no visual change to the
// pane); data-via carries the normalized space-separated path for the field.
function viaSpan(raw, prefix) {
  const path = normViaPath(raw);
  if (!path) return '<span class="h-via"></span>';
  const shown = (prefix || "") + String(raw || "").replace(/^via\s+/i, "").trim();
  const attr = esc(path).replace(/"/g, "&quot;").replace(/'/g, "&#39;");
  return `<span class="h-via clickable" data-via="${attr}" title="Click to load this path">${esc(shown)}</span>`;
}

// ── Dedup path merging ─────────────────────────────────────────────────
// A packet carries its whole digi route from the moment it is transmitted, so
// a duplicate copy never introduces a surprise digi — what it adds is the
// "has been repeated" marker (*, the AX.25 H bit) on the digis it has already
// passed through. With dedup on we keep ONE entry per packet and union that
// knowledge into it, so the path visibly walks down the route as repeats are
// heard: KBETH,KELSO -> KBETH*,KELSO -> KBETH*,KELSO*.
function viaTokensFromHeader(hdr) {
  if (!hdr) return [];
  const m = String(hdr).match(/\bvia\s+(.+?)(?=\s+(?:ctl|len|pid)\b|$)/i);
  if (!m) return [];
  const toks = m[1].trim().split(/[,\s]+/).filter(Boolean);
  // Only infer "this digi already repeated it" (a non-last hop) when the TNC is
  // demonstrably emitting H-bit markers at all. If the header carries no star
  // anywhere we invent none — no false claims about what repeated the frame.
  const tncMarksHops = toks.some((t) => /\*$/.test(t));
  return toks.map((t, i) => ({
    call: t.replace(/\*+$/, "").toUpperCase(),
    star: /\*$/.test(t) || (tncMarksHops && i < toks.length - 1),
  }));
}

// Union one copy's path into an entry's accumulated path (idempotent, so it is
// safe to re-run on every render).
function mergeViaInto(entry, tokens) {
  if (!tokens.length) return;
  if (!entry.dedupVia) entry.dedupVia = [];
  for (const t of tokens) {
    const hit = entry.dedupVia.find((c) => c.call === t.call);
    if (hit) hit.star = hit.star || t.star;
    else entry.dedupVia.push({ call: t.call, star: t.star });
  }
}

// What the pane should display as this entry's path: the merged path when
// dedup is on (it carries the stars), otherwise the entry's own raw path.
function displayVia(entry, hdr) {
  if (settings.deduplicatePackets) {
    const merged = dedupViaText(entry);
    if (merged) return merged;
  }
  const m = String(hdr || "").match(/\bvia\s+(.+?)(?=\s+(?:ctl|len|pid)\b|$)/i);
  return m ? m[1].trim() : "";
}

function dedupViaText(entry) {
  if (!entry.dedupVia || !entry.dedupVia.length) return "";
  return entry.dedupVia.map((c) => c.call + (c.star ? "*" : "")).join(",");
}

// ── Unproto header rendering ───────────────────────────────────────────
// A frame can arrive with a zeroed address field (six NUL bytes instead of a
// callsign) — a real on-air condition, not a decode error: Direwolf flags it
// as "Station address ... is empty!  This is not a valid AX.25 frame." The
// backend faithfully sends src/dst as "" for those.
const MISSING_CALL = "??????";

// Callsign cell: escaped text, or Direwolf's own "??????" placeholder when the
// frame carried no callsign there. The nested span is what marks it as invalid
// (see `.u-header .h-missing`), so a blank never looks like a broken column.
function callHtml(call) {
  const s = String(call == null ? "" : call).trim();
  if (s) return esc(s);
  return `<span class="h-missing" title="No callsign in this address field — the sender transmitted a zeroed address (invalid AX.25 frame)">${MISSING_CALL}</span>`;
}

// Build the detailed header from the STRUCTURED fields, never by re-splitting
// the pre-formatted radio header with one regex. That regex had two failure
// modes once a field was empty: with no destination the lazy group swallowed
// "ctl" and displayed it as the destination callsign; with no source it failed
// to match at all, leaving the whole line as one bare text node inside
// .u-header — so it took .u-header's callsign colour and every per-token colour
// (yellow time, dim meta) was lost. Here the address segment is stripped by
// exact length (we know src/dst), and only the "via ... ctl ..." tail is text.
function unprotoHeaderHtml(entry) {
  // "radio: fm <src> to <dst> [via ...] ctl ..." → "<src> to <dst> [via ...] ctl ..."
  // (the \s+ after `fm` also absorbs the doubled space when the source is empty)
  const body = String(entry.radioHeader || "").replace(/^radio:\s*/i, "").replace(/^fm\s+/i, "").trimEnd();
  const segParts = [];
  if (entry.src) segParts.push(entry.src);
  segParts.push("to");
  if (entry.dst) segParts.push(entry.dst);
  const seg = segParts.join(" ");
  const tail = body.startsWith(seg) ? body.slice(seg.length) : "";
  // Split the tail at the "ctl" token: everything before it is the digi path,
  // everything from it on is the control/length metadata.
  let viaTxt = "";
  let meta = tail.trim();
  const m = /(^|\s)ctl(\s|$)/i.exec(tail);
  if (m) {
    viaTxt = tail.slice(0, m.index);
    meta = tail.slice(m.index).trim();
  }
  const viaHtml = settings.hideVia || !viaTxt.trim() ? "" : viaSpan(displayVia(entry, viaTxt), " via ");
  const metaHtml = meta ? `<span class="h-meta">${esc(meta)}</span>` : "";
  return (
    `<span class="h-time">${esc(entry.ts)}</span> ` +
    `<span class="h-src">${callHtml(entry.src)}</span> ` +
    `<span class="h-to">to</span> ` +
    `<span class="h-dst">${callHtml(entry.dst)}</span>` +
    viaHtml +
    (metaHtml ? " " + metaHtml : "")
  );
}

function renderUnproto() {
  unprotoData.innerHTML = "";
  unprotoCount = 0;
  // Pre-pass: with dedup on, merge every duplicate copy's path knowledge into
  // the entry that will be displayed BEFORE rendering, so the retained entry
  // shows the accumulated stars on the very frame they arrive (a single-pass
  // merge would render the kept entry before its duplicates were seen).
  if (settings.deduplicatePackets) {
    const firstByKey = new Map();
    for (const f of unprotoFrames) {
      const k = f.src + "|" + f.dst + "|" + phash(f.payload);
      const first = firstByKey.get(k);
      if (first) mergeViaInto(first, viaTokensFromHeader(f.radioHeader));
      else firstByKey.set(k, f);
    }
  }
  const seen = new Set();   // dedup keys already rendered
  for (let idx = 0; idx < unprotoFrames.length; idx++) {
    const entry = unprotoFrames[idx];
    if (settings.simpleUnproto && settings.unprotoIgnoredDestinations) {
      const ignored = settings.unprotoIgnoredDestinations.toUpperCase().split(/[, ]+/).filter(Boolean);
      if (ignored.includes(entry.dst.toUpperCase())) continue;
    }
    if (settings.deduplicatePackets) {
      const key = entry.src + "|" + entry.dst + "|" + phash(entry.payload);
      // Duplicate copy: its path has already been merged into the kept entry
      // by the pre-pass, so just don't render it. The stored raw header is
      // never modified — switching dedup off restores the untouched originals.
      if (seen.has(key)) continue;
      seen.add(key);
    }
    const ee = document.createElement("div");
    ee.className = "u-entry";
    let out = "";
    const hdr = entry.radioHeader;
    const ft = entry.frameType || "UI";
    if (hdr) {
      if (settings.simpleUnproto) {
        // Simple mode shows the full digi path (merged + starred when dedup
        // is on). Clicking loads exactly what is displayed.
        let uv = '<span class="h-via"></span>';
        if (!settings.hideVia && hdr) uv = viaSpan(displayVia(entry, hdr), " via ");
        out += `<div class="u-header"><span class="h-time">${esc(entry.ts)}</span> <span class="h-src">${callHtml(entry.src)}</span> to <span class="h-dst">${callHtml(entry.dst)}</span>${uv}</div>`;
      } else {
        out += `<div class="u-header">${unprotoHeaderHtml(entry)}</div>`;
      }
    } else {
      out += `<div class="u-header"><span class="h-time">${esc(entry.ts)}</span> <span class="h-src">${callHtml(entry.src)}</span> <span class="h-meta">${callHtml(entry.dst)} ${esc(ft)}</span></div>`;
    }
    const ctrlFrames = ["SABM+", "SABM-", "UA+", "UA-", "DISC+", "DISC-", "DM+", "DM-", "FRMR+", "FRMR-", "SABME+", "SABME-", "RR", "RNR", "REJ", "SREJ", "XID+", "XID-"];
    const lines = entry.payload.split(/[\r\n]+/).filter((l) => l.length > 0);
    if (lines.length > 0 && !ctrlFrames.includes(ft)) {
      for (let li = 0; li < lines.length; li++) {
        out += `<div class="${entry.sent ? "u-payload sent" : "u-payload"}">${esc(lines[li])}</div>`;
      }
    }
    ee.innerHTML = out;
    unprotoData.appendChild(ee);
    unprotoCount++;
  }
  uCount.textContent = `(${unprotoCount})`;
  unprotoData.scrollTop = unprotoData.scrollHeight;
  const mxd = settings.maxLines || 500;
  while (unprotoData.children.length > mxd) {
    unprotoData.removeChild(unprotoData.firstChild);
    unprotoCount--;
    uCount.textContent = `(${unprotoCount})`;
  }
}

// Unproto toolbar toggles
$("#u-dedup-btn").onclick = async () => {
  settings.deduplicatePackets = !settings.deduplicatePackets;
  $("#u-dedup-btn").classList.toggle("active", settings.deduplicatePackets);
  const dd = document.querySelector("#set-dedup");
  if (dd) dd.checked = settings.deduplicatePackets;
  renderUnproto();
  savePathwayField("deduplicatePackets", settings.deduplicatePackets);
};
$("#u-simple-btn").onclick = async () => {
  settings.simpleUnproto = !settings.simpleUnproto;
  $("#u-simple-btn").classList.toggle("active", settings.simpleUnproto);
  const ds = document.querySelector("#set-simple-unproto");
  if (ds) ds.checked = settings.simpleUnproto;
  renderUnproto();
  const lp = document.getElementById("left-panel");
  const dv = document.getElementById("divider");
  if (lp) lp.style.display = settings.onlyUnproto ? "none" : "";
  if (dv) dv.style.display = settings.onlyUnproto ? "none" : "";
  savePathwayField("simpleUnproto", settings.simpleUnproto);
};
$("#u-only-btn").onclick = async () => {
  settings.onlyUnproto = !settings.onlyUnproto;
  $("#u-only-btn").classList.toggle("active", settings.onlyUnproto);
  const ds2 = document.querySelector("#set-only-unproto");
  if (ds2) ds2.checked = settings.onlyUnproto;
  const lp = document.getElementById("left-panel");
  const dv = document.getElementById("divider");
  if (lp) lp.style.display = settings.onlyUnproto ? "none" : "";
  if (dv) dv.style.display = settings.onlyUnproto ? "none" : "";
  savePathwayField("onlyUnproto", settings.onlyUnproto);
};
uClear.onclick = () => {
  unprotoData.innerHTML = "";
  unprotoCount = 0;
  uCount.textContent = "(0)";
  unprotoFrames.length = 0;
};
$("#left-clear").onclick = () => {
  if (settings.rawKissDisplay) { rawKissEntries = []; renderTab(activeTab); }
  else { tabs[activeTab].msgs = []; renderTab(activeTab); }
};
unprotoSend.onclick = () => sendUnproto();

function saveUnprotoTo() {
  settings.unprotoTo = unprotoTo.value.trim().toUpperCase();
  savePathwayField("unprotoTo", settings.unprotoTo);
}
function savePathwayField(field, val) {
  // Merge-save a single settings field: load the full settings from disk,
  // overlay ONLY this field, then save. Re-saving the module snapshot (as the
  // old code did) can clobber newer disk changes made by other components
  // (e.g. beacon.js disabling the beacon) and even re-enable things the user
  // turned off.
  (async () => {
    let base;
    try { base = await invoke("load_settings"); } catch (e) { base = null; }
    const merged = (base && typeof base === "object" && Object.keys(base).length) ? base : { ...DEFAULT_SETTINGS };
    merged[field] = val;
    try { await invoke("save_settings", { settings: merged }); }
    catch (e) { console.error("save_settings failed for " + field, e); }
  })();
}
function saveUnprotoVia() {
  settings.unprotoVia = unprotoVia.value.trim().toUpperCase();
  savePathwayField("unprotoVia", settings.unprotoVia);
}
let unprotoToSaveTimer = null;
let unprotoViaSaveTimer = null;
function scheduleUnprotoToSave() { clearTimeout(unprotoToSaveTimer); unprotoToSaveTimer = setTimeout(saveUnprotoTo, 300); }
function scheduleUnprotoViaSave() { clearTimeout(unprotoViaSaveTimer); unprotoViaSaveTimer = setTimeout(saveUnprotoVia, 300); }

// ── Reverse the Via path order (⇄ button at the end of the Via field) ──
// Flips the hop order of whatever is currently typed/loaded in the field so a
// return path can be reused on the way back without retyping it. The field's
// own separator style is preserved (commas stay commas, otherwise spaces).
const unprotoViaRev = $("#unproto-via-rev");
function viaPathParts(raw) {
  return String(raw || "").trim().split(/[\s,]+/).filter(Boolean);
}
function syncViaRevState() {
  if (!unprotoViaRev) return;
  // Dim only — never hard-disable, so a stale flag can't swallow a real click.
  const idle = viaPathParts(unprotoVia.value).length < 2;
  unprotoViaRev.dataset.idle = idle ? "1" : "0";
  unprotoViaRev.setAttribute("aria-disabled", idle ? "true" : "false");
}
function reverseViaPath() {
  const raw = unprotoVia.value.trim();
  const parts = viaPathParts(raw);
  if (parts.length < 2) return;              // nothing (or one hop) to swap
  const sep = raw.includes(",") ? "," : " ";
  unprotoVia.value = parts.reverse().join(sep);
  unprotoVia.dispatchEvent(new Event("input"));   // upper-case + save + suggestions
  if (window.resetHistoryNav) window.resetHistoryNav("unproto-via");
  if (window.hideSuggestions) window.hideSuggestions("unproto-via");
  saveUnprotoVia();
  syncViaRevState();
}
if (unprotoViaRev) {
  unprotoViaRev.onclick = reverseViaPath;
  unprotoVia.addEventListener("input", syncViaRevState);
  unprotoVia.addEventListener("keyup", syncViaRevState);   // arrow-history recall sets .value without an input event
  unprotoVia.addEventListener("valuepicked", syncViaRevState);   // history popup pick
  window.syncViaRevState = syncViaRevState;
  syncViaRevState();
}
// ── Click a digi path in the unproto pane → load it into the via field ──
// Field-fill only: nothing is written to history here. History still only
// records a path when Send is actually clicked (see history.js), so a clicked
// path that was never sent is invisible to the up-arrow nav.
let viaClickDown = null;
let viaClickHadSelection = false;
unprotoData.addEventListener("mousedown", (e) => {
  const span = e.target.closest ? e.target.closest(".h-via[data-via]") : null;
  viaClickDown = span ? { x: e.clientX, y: e.clientY } : null;
  // Snapshot the selection BEFORE the default mousedown action collapses it:
  // if the user had text selected, this click is a copy/dismiss gesture, not
  // a "load this path" request.
  const sel = window.getSelection();
  viaClickHadSelection = !!(sel && !sel.isCollapsed);
});
unprotoData.addEventListener("click", (e) => {
  const span = e.target.closest ? e.target.closest(".h-via[data-via]") : null;
  if (!span) return;
  // Don't hijack a drag-select — copying text out of the log must still work.
  const sel = window.getSelection();
  if (viaClickHadSelection || (sel && !sel.isCollapsed)) return;
  if (viaClickDown && (Math.abs(e.clientX - viaClickDown.x) > 4 || Math.abs(e.clientY - viaClickDown.y) > 4)) return;
  const path = span.getAttribute("data-via") || "";
  if (!path) return;
  unprotoVia.value = path;
  // Reset arrow-nav so Up goes to the last SENT path, not this clicked one.
  if (window.resetHistoryNav) window.resetHistoryNav("unproto-via");
  unprotoVia.focus({ preventScroll: true });
  unprotoVia.setSelectionRange(path.length, path.length);
  if (window.hideSuggestions) window.hideSuggestions("unproto-via");  // keep the dropdown from popping over the pane
  scheduleUnprotoViaSave();  // persist the field like typing would
  syncViaRevState();
});

unprotoTo.addEventListener("input", scheduleUnprotoToSave);
unprotoTo.onchange = saveUnprotoTo;
unprotoVia.addEventListener("input", scheduleUnprotoViaSave);
unprotoVia.onchange = saveUnprotoVia;

unprotoMsg.onkeydown = (e) => {
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    sendUnproto();
  }
  // Arrow history nav owned by history.js — see note above.
};

async function sendUnproto() {
  const to = unprotoTo.value.trim().toUpperCase();
  const msg = unprotoMsg.value.trim();
  const via = unprotoVia.value.trim();
  settings.unprotoTo = to;
  settings.unprotoVia = via.trim().toUpperCase();
  savePathwayField("unprotoTo", settings.unprotoTo);
  savePathwayField("unprotoVia", settings.unprotoVia);
  if (!to || !msg || !conn || !conn.cx) return;
  const parts = to.split("-");
  const base = parts[0];
  const ssid = (parts.length > 1 && parseInt(parts[1])) || 0;
  try {
    await invoke(connCmd("ax25_send_ui", "agw_send_ui"), { connId: conn.id, dest: base, destSsid: ssid, text: msg, via });
    if (window.resetHistoryNav) window.resetHistoryNav("unproto-msg");
    unprotoMsg.value = "";
    unprotoStatus.textContent = "";
  } catch (err) {
    unprotoStatus.textContent = "\u2715 " + err;
    unprotoStatus.style.color = "var(--red)";
  }
}

// ── Settings load / save ──
// Mirror of the Rust-side migration in settings.rs: stored font fields can be
// legacy absolute px (≤0.11.17) or the experiment-round offsets. Normalize so
// the browser preview (whose shim bypasses Rust) behaves exactly like the real
// app: app = absolute px 10-25 (old offset ≤5 → default 18); conn/unproto =
// offsets -5..+5 (legacy px p → offset p - base, so it renders the same).
function normalizeFontSettings(s) {
  const a = s.appFontSize ?? 18;
  s.appFontSize = a <= 5 ? 18 : Math.min(25, Math.max(10, a));
  const base = s.appFontSize;
  const norm = (v, fallback) => {
    const n = v ?? fallback;
    return n > 5 ? n - base : Math.min(5, Math.max(-5, n));
  };
  s.connFontSize = norm(s.connFontSize, -2);
  s.unprotoFontSize = norm(s.unprotoFontSize, -2);
  return s;
}

function applyFontsAndTheme() {
  // App Font Size is an absolute px base (10-25). The whole chrome (topbar,
  // buttons, badges, tabs, dialogs — everything not pane-specific) derives
  // from --app-font-size via em units. Connected-mode and Unproto panes are
  // OFFSETS (-5..+5) from that base: base 18 + -2 → 16px, and when the base
  // moves they ride along (base 20 + -2 → 18px). So one "bigness" knob
  // scales everything, and the two pane knobs fine-tune each pane relative
  // to it. Rendered sizes are clamped 8-30 so extreme combos stay legible.
  const BASE_DEFAULT = 18; // settings.rs default base px
  const clampPx = (v) => Math.min(30, Math.max(8, v));
  const base = Math.min(25, Math.max(10, settings.appFontSize || BASE_DEFAULT));
  const conn = clampPx(base + (settings.connFontSize ?? -2));
  const unproto = clampPx(base + (settings.unprotoFontSize ?? -2));
  const px = (v) => Math.round(v) + "px";
  document.documentElement.style.setProperty("--app-font-size", px(base));
  document.documentElement.style.setProperty("--conn-font-size", px(conn));
  document.documentElement.style.setProperty("--unproto-font-size", px(unproto));
  document.documentElement.setAttribute("data-theme", settings.theme === "dark" ? "" : settings.theme || "");
  // Live hints in the settings modal: offset → rendered px
  const hint = (id, offset, rendered) => {
    const el = document.getElementById(id);
    if (el) el.textContent = "(" + (offset > 0 ? "+" : "") + offset + " → " + rendered + "px)";
  };
  hint("conn-fontsize-hint", settings.connFontSize ?? -2, conn);
  hint("unproto-fontsize-hint", settings.unprotoFontSize ?? -2, unproto);
  // The connect-button width is measured text, so re-measure whenever the
  // app font size changes.
  sizeConnectBtn();
}

function applyPanelVisibility() {
  const lp = document.getElementById("left-panel");
  const dv = document.getElementById("divider");
  if (lp) lp.style.display = settings.onlyUnproto ? "none" : "";
  if (dv) dv.style.display = settings.onlyUnproto ? "none" : "";
  // Protocol-dependent chrome. This must live here as well as in the Settings
  // modal's dropdown handler: an auto-connect start never touches that
  // dropdown, so deriving the console button from it alone left the button
  // invisible until Settings was opened once.
  const tc = document.getElementById("tnc-console-btn");
  if (tc) tc.style.display = isSerial() ? "" : "none";
}

// ── Browser mode: the backend owns the TNC connection ─────
//
// The page is a VIEWER. It never dials on load and never tears a link down:
// a reload used to re-open the serial port (which aborts the beacon task,
// drops AX.25 sessions and resets the beacon schedule) because the serial
// branch skipped adoption entirely and the TCP branch only matched host+port.
//
// Now the page asks the backend what it holds and adopts that:
//   * TCP/AGWPE — same host and port
//   * KISS-SERIAL — same device path (the backend stores it in `host`)
// Only an explicit Connect/Disconnect click changes the link. The same command
// works in the desktop WebView and in a browser tab, so both shells show the
// app's real status rather than the page's guesses.
function backendState() {
  return invoke("connection_snapshot")
    .then((list) => ({ connections: list }))
    .catch(() => null);
}

function configuredTarget() {
  if (isSerial()) return { device: (settings.serialPort || "").trim() };
  return { host: (settings.host || "").trim(), port: Number(settings.port) || 0 };
}

function endpointMatches(live, target) {
  const proto = String(live.protocol || "").toUpperCase();
  if (proto === "SERIAL" || target.device !== undefined) {
    return live.host === target.device;
  }
  return live.host === target.host && Number(live.port) === Number(target.port);
}

function adoptExistingConnection(target) {
  const t = target || configuredTarget();
  return backendState().then((st) => adoptFromList(st && st.connections, t));
}

// Ask the backend for its state and render it. Called at page load and when
// the backend reports a link it opened by itself.
function syncWithBackend() {
  return backendState().then((st) => {
    if (!st) return false;
    if (adoptFromList(st.connections, configuredTarget())) return true;
    // Nothing up for our endpoint: say so plainly instead of showing a stale
    // "Connected" from an earlier tab or an earlier link.
    if (!conn) {
      renderEndpointBadge();
      setConnStatus("idle", "Disconnected");
      setConnectBtn("Connect");
      sendBtn.disabled = true;
      unprotoSend.disabled = true;
    }
    return false;
  });
}

function adoptFromList(list, target) {
  const t = target || configuredTarget();
  const live = (list || []).find((c) => c.connected && endpointMatches(c, t));
  if (!live) return false;
  const liveIsSerial = String(live.protocol || "").toUpperCase() === "SERIAL";
  conn = {
    id: live.id,
    host: live.host,
    port: live.port,
    cx: true,
    proto: liveIsSerial ? "KISS-SERIAL" : settings.protocol,
    // The server does not report this; an adopted serial session used whatever
    // the setting says, since the adopting tab did not dial it.
    enteredKiss: liveIsSerial && settings.tncInitKiss !== false,
  };
  hostEl.value = live.host;
  portEl.value = live.port;
  hostEl.disabled = true;
  portEl.disabled = true;
  renderEndpointBadge();
  setConnStatus("connected", "Connected");
  setConnectBtn("Disconnect", "disconnect");
  sendBtn.disabled = false;
  unprotoSend.disabled = false;
  tabMsg(
    activeTab,
    "sys",
    liveIsSerial
      ? "Showing the server's live TNC link: " + live.host
      : "Showing the server's live TNC link: " + live.host + ":" + live.port
  );
  // Live AX.25 sessions the backend is holding (e.g. a board user mid-call)
  // are part of the app's status too, so name them rather than showing an
  // empty tab bar.
  (live.tabs || []).forEach((t2) => {
    tabMsg(activeTab, "sys", `C${(t2.tab || 0) + 1} is already ${t2.state} with ${t2.remote || "?"}`);
  });
  return true;
}

async function loadSettings() {
  try {
    const t = await invoke("load_settings");
    settings = normalizeFontSettings(t);
    syncProtocolLabel(settings.protocol);
    // Keep the hidden <select> in step too: it is what applyProtocolDefaults()
    // and fieldsCollect() read, and a stale value there is a trap waiting for
    // the next caller that runs before the Settings modal populates.
    const protoSel = document.getElementById("set-protocol");
    if (protoSel && settings.protocol) protoSel.value = settings.protocol;
    settings.unprotoColors = void 0;
    if (t.callsign) hostEl.placeholder = t.callsign;
    // For a serial TNC the endpoint is the device + baud; host/port belong to
    // the TCP transports and must survive untouched.
    if (t.protocol === "KISS-SERIAL") {
      if (t.serialPort) hostEl.value = t.serialPort;
      if (t.baud) portEl.value = t.baud;
    } else {
      if (t.host) hostEl.value = t.host;
      if (t.port) portEl.value = t.port;
    }
    if (t.unprotoTo) unprotoTo.value = t.unprotoTo;
    if (t.unprotoVia) unprotoVia.value = t.unprotoVia;
    syncViaRevState();
    applyFontsAndTheme();
    renderEndpointBadge();
    const autoTarget = t.protocol === "KISS-SERIAL" ? t.serialPort : t.host;
    if (t.autoConnect && t.callsign && autoTarget) {
      // The backend runs auto-connect itself (app::supervisor), so the page
      // does not dial. It asks the server what it has and renders that; if the
      // backend is still dialling, the `tnc-connected` event brings it in.
      setTimeout(syncWithBackend, 400);
    } else {
      // Even with auto-connect off, the page must show the app's real status.
      setTimeout(syncWithBackend, 400);
    }
    $("#u-dedup-btn").classList.toggle("active", settings.deduplicatePackets);
    $("#u-simple-btn").classList.toggle("active", settings.simpleUnproto);
    $("#u-only-btn").classList.toggle("active", settings.onlyUnproto);
    applyPanelVisibility();
  } catch (e) {
    settings = { ...DEFAULT_SETTINGS };
    $("#u-dedup-btn").classList.toggle("active", settings.deduplicatePackets);
    $("#u-simple-btn").classList.toggle("active", settings.simpleUnproto);
  }
}

loadSettings();

// Settings modal: populate from settings when opened

// ── Settings modal: single declarative field spec ─────────
// Each entry maps one form input <-> one settings key, with explicit
// pull (input -> settings value on save) and push (settings -> input on
// populate). Driving both directions from ONE table removes the hand-rolled
// duplication that let the two halves drift apart. The save button uses the
// documented merge-save strategy (load full settings from disk, overlay only
// the fields the form owns), matching the connect path.
const SETTING_FIELDS = [
  { id: "set-call", key: "callsign",
    pull: (el) => el.value.toUpperCase(),
    push: (el, v) => { el.value = v || ""; } },
  // host/port default to the live connection during populate (see fieldsPopulate).
  { id: "set-host", key: "host",
    pull: (el) => el.value,
    push: (el, v) => { el.value = v || ""; } },
  { id: "set-port", key: "port",
    pull: (el) => parseInt(el.value) || 8000,
    push: (el, v) => { el.value = v ?? 8000; } },
  // Serial KISS (local hardware TNC). Separate keys from host/port so
  // switching transports never clobbers the other transport's endpoint.
  { id: "set-serial-port", key: "serialPort",
    pull: (el) => el.value || "",
    push: (el, v) => { el.value = v || ""; } },
  { id: "set-baud", key: "baud",
    pull: (el) => parseInt(el.value) || 9600,
    push: (el, v) => { el.value = String(v || 9600); } },
  { id: "set-tnc-init", key: "tncInitKiss",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = v !== false; } },
  { id: "set-autoconnect", key: "autoConnect",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-kiss-p", key: "kissP",
    pull: (el) => parseInt(el.value) || 63,
    push: (el, v) => { el.value = v ?? 63; } },
  { id: "set-kiss-slot", key: "kissSlotTime",
    pull: (el) => parseInt(el.value) || 10,
    push: (el, v) => { el.value = v ?? 10; } },
  { id: "set-kiss-txdelay", key: "kissTxdelay",
    pull: (el) => parseInt(el.value) || 30,
    push: (el, v) => { el.value = v ?? 30; } },
  // AX.25 timers are stored in ms but shown/edited in deciseconds.
  { id: "set-kiss-t1", key: "kissT1Ms",
    pull: (el) => (parseInt(el.value) || 1000) * 10,
    push: (el, v) => { el.value = (v ?? 10000) / 10; } },
  { id: "set-kiss-t2", key: "kissT2Ms",
    pull: (el) => (parseInt(el.value) || 100) * 10,
    push: (el, v) => { el.value = (v ?? 1000) / 10; } },
  { id: "set-kiss-t3", key: "kissT3Ms",
    pull: (el) => (parseInt(el.value) || 30000) * 10,
    push: (el, v) => { el.value = (v ?? 300000) / 10; } },
  { id: "set-kiss-kacheck", key: "kissKaCheckMs",
    pull: (el) => (parseInt(el.value) || 6000) * 10,
    push: (el, v) => { el.value = (v ?? 60000) / 10; } },
  { id: "set-kiss-n2", key: "kissN2Max",
    pull: (el) => parseInt(el.value) || 5,
    push: (el, v) => { el.value = v ?? 5; } },
  { id: "set-mb-enabled", key: "messageBoardEnabled",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  // MB callsign is one input holding "CALL-SSID"; split on pull, compose on push.
  { id: "set-mb-callsign", key: "messageBoardCallsign",
    pull: (el) => { const m = el.value.toUpperCase().match(/^(.*)-(\d+)$/); return m ? m[1] : el.value.toUpperCase(); },
    push: () => {} },  // composed specially below from both halves
  { id: "set-mb-sysops", key: "messageBoardSysops",
    pull: (el) => el.value.toUpperCase(),
    push: (el, v) => { el.value = v || ""; } },
  { id: "set-mb-privacy", key: "messageBoardPrivacy",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-mb-aliases", key: "messageBoardPublicAliases",
    pull: (el) => el.value.toUpperCase() || "ALL",
    push: (el, v) => { el.value = v || "ALL"; } },
  { id: "set-mb-maxpacket", key: "messageBoardMaxPacketSize",
    pull: (el) => Math.min(256, Math.max(32, parseInt(el.value) || 250)),
    push: (el, v) => { el.value = v || 250; } },
  { id: "set-show-endpoint", key: "showEndpointBadge",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = v !== false; } },
  { id: "set-beacon-enabled", key: "beaconEnabled",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-beacon", key: "beacon",
    pull: (el) => el.value,
    push: (el, v) => { el.value = v || ""; } },
  { id: "set-beacon-int", key: "beaconInterval",
    pull: (el) => parseInt(el.value) || 1,
    push: (el, v) => { el.value = v || 1; } },
  { id: "set-beacon-dest", key: "beaconDest",
    pull: (el) => el.value.toUpperCase() || "BEACON",
    push: (el, v) => { el.value = v || "BEACON"; } },
  { id: "set-beacon-via", key: "beaconVia",
    pull: (el) => el.value.toUpperCase() || "",
    push: (el, v) => { el.value = v || ""; } },
  { id: "set-app-fontsize", key: "appFontSize",
    pull: (el) => Math.min(25, Math.max(10, parseInt(el.value, 10) || 18)),
    push: (el, v) => { el.value = v ?? 18; } },
  { id: "set-conn-fontsize", key: "connFontSize",
    pull: (el) => { const v = parseInt(el.value, 10); return Number.isNaN(v) ? -2 : Math.min(5, Math.max(-5, v)); },
    push: (el, v) => { el.value = v ?? -2; } },
  { id: "set-unproto-fontsize", key: "unprotoFontSize",
    pull: (el) => { const v = parseInt(el.value, 10); return Number.isNaN(v) ? -2 : Math.min(5, Math.max(-5, v)); },
    push: (el, v) => { el.value = v ?? -2; } },
  { id: "set-rawkiss", key: "rawKissDisplay",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-debugtx", key: "debugTxEnabled",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = v !== false; } },
  { id: "set-dedup", key: "deduplicatePackets",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-theme", key: "theme",
    pull: (el) => el.value,
    push: (el, v) => { el.value = v || "dark"; } },
  { id: "set-simple-unproto", key: "simpleUnproto",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-only-unproto", key: "onlyUnproto",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-hide-via", key: "hideVia",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = !!v; } },
  { id: "set-ignored-dest", key: "unprotoIgnoredDestinations",
    pull: (el) => el.value.toUpperCase(),
    push: (el, v) => { el.value = v || ""; } },
  { id: "set-protocol", key: "protocol",
    pull: (el) => el.value,
    push: (el, v) => { el.value = v || "KISS"; } },
  // Sounds for direct-chat alerts (incoming connect + remote :BELL / :RING).
  { id: "set-sound-connect", key: "soundConnect",
    pull: (el) => el.value || "ding",
    push: (el, v) => { el.value = v || "ding"; } },
  { id: "set-sound-bell", key: "soundBell",
    pull: (el) => el.value || "double",
    push: (el, v) => { el.value = v || "double"; } },
  { id: "set-sound-volume", key: "soundVolume",
    pull: (el) => parseInt(el.value) || 0,
    push: (el, v) => { el.value = v ?? 70; } },
];

function fieldsPopulate(prefs) {
  SETTING_FIELDS.forEach((f) => {
    if (f.id === "set-mb-callsign") return;
    f.push($("#" + f.id), prefs[f.key]);
  });
  // Host/port come from the live connection only when the live transport is a
  // socket. For a serial TNC the display fields hold the device path and baud,
  // and copying those in here wrote them over the saved TCP endpoint on Save.
  const serialProto = prefs.protocol === "KISS-SERIAL";
  $("#set-host").value = (!serialProto && hostEl.value) || prefs.host || "";
  $("#set-port").value = (!serialProto && portEl.value) || (prefs.port ?? 8000);
  // MB callsign input is composed from the callsign + ssid halves.
  const mbv = prefs.messageBoardCallsign
    ? prefs.messageBoardCallsign + "-" + (typeof prefs.messageBoardSsid === "number" ? prefs.messageBoardSsid : 1)
    : (prefs.callsign ? prefs.callsign.toUpperCase() + "-1" : "");
  $("#set-mb-callsign").value = mbv;
  // Conditional visibility driven by current values (not part of the value spec).
  // KISS parameters apply to both KISS transports, not just the TCP one.
  $("#kiss-settings-group").style.display = prefs.protocol === "AGWPE" ? "none" : "";
  $("#mb-aliases-row").style.display = prefs.messageBoardPrivacy ? "" : "none";
  // Sync the custom protocol select's visible label.
  syncProtocolLabel(prefs.protocol);
  // Same visibility rules as picking the protocol by hand, so a restart never
  // shows one protocol's transport group under another's name.
  if (typeof window.applyProtocolDefaults === "function") window.applyProtocolDefaults(false);
}

// The collapsed protocol dropdown is a plain div, so it does not follow the
// hidden <select>. Without this it sits on whatever the HTML was authored with
// (AGWPE) until Settings is opened and populated.
function syncProtocolLabel(proto) {
  const sel = document.getElementById("cs-protocol-selected");
  const text = sel && sel.querySelector(".cs-text");
  const opt = document.querySelector('.cs-opt[data-value="' + (proto || "") + '"]');
  if (text && opt) text.innerHTML = opt.innerHTML;
}

function fieldsCollect(base) {
  // Merge the form's fields onto an existing settings object (merge-save).
  SETTING_FIELDS.forEach((f) => {
    if (f.id === "set-mb-callsign") {
      const v = $("#" + f.id).value.toUpperCase();
      const m = v.match(/^(.*)-(\d+)$/);
      base.messageBoardCallsign = m ? m[1] : v;
      base.messageBoardSsid = m ? parseInt(m[2]) : 1;
      return;
    }
    // Host/port are the TCP transports' endpoint. While a serial TNC is
    // selected those widgets describe nothing, and writing them over the saved
    // TCP endpoint is what lost the user's IP.
    if ((f.key === "host" || f.key === "port") && $("#set-protocol").value === "KISS-SERIAL") return;
    base[f.key] = f.pull($("#" + f.id));
  });
  return base;
}

// Settings modal: populate from settings when opened
settingsBtn.onclick = () => {
  const prefs = Object.keys(settings).length ? settings : { ...DEFAULT_SETTINGS };
  fieldsPopulate(prefs);
  settingsOverlay.classList.add("open");
  $("#u-dedup-btn").classList.toggle("active", settings.deduplicatePackets);
  $("#u-simple-btn").classList.toggle("active", settings.simpleUnproto);
};

$("#close-settings").onclick = () => settingsOverlay.classList.remove("open");
$("#settings-cancel").onclick = () => settingsOverlay.classList.remove("open");

// Sounds section: each Test button previews exactly what the selected sound
// will play, at the volume currently set in the dialog.
["set-sound-connect", "set-sound-bell"].forEach((id) => {
  const btn = document.querySelector('[data-sound-test="' + id + '"]');
  if (!btn) return;
  btn.onclick = () => {
    const sel = document.getElementById(id);
    const vol = document.getElementById("set-sound-volume");
    playSound(sel ? sel.value : "", vol ? parseInt(vol.value) : 70);
  };
});

$("#settings-reset").onclick = async () => {
  try {
    await invoke("reset_settings");
    settingsOverlay.classList.remove("open");
    document.getElementById("reset-overlay").classList.add("open");
  } catch (e) {
    console.error("reset failed", e);
  }
};
$("#close-reset-overlay").onclick = () => document.getElementById("reset-overlay").classList.remove("open");

$("#settings-save").onclick = async () => {
  // Merge-save: start from the full settings on disk and overlay ONLY the
  // fields the modal owns (via the declarative spec), so no unrelated field
  // is ever wiped — the same strategy the connect path uses.
  let saved;
  try { saved = await invoke("load_settings"); } catch (e) { saved = null; }
  const base = (saved && typeof saved === "object" && Object.keys(saved).length) ? saved : { ...DEFAULT_SETTINGS };
  fieldsCollect(base);
  // The two unproto compose inputs are outside the modal but were part of
  // the old save; keep writing them so their content persists.
  base.unprotoTo = unprotoTo.value.trim();
  base.unprotoVia = unprotoVia.value.trim();
  settings = base;
  applyFontsAndTheme();
  renderEndpointBadge();
  hostEl.value = settings.host;
  portEl.value = settings.port;
  hostEl.placeholder = "IP or hostname";
  try {
    await invoke("save_settings", { settings });
    // Let the top-bar badges (PBBS, BEACON) re-read disk truth instead of
    // waiting for the next page load to notice the change.
    window.dispatchEvent(new CustomEvent("k2k-settings-saved"));
  } catch (e) {
    console.error("save failed", e);
  }
  $("#u-simple-btn").classList.toggle("active", settings.simpleUnproto);
  $("#u-dedup-btn").classList.toggle("active", settings.deduplicatePackets);
  settingsOverlay.classList.remove("open");
  renderUnproto();
  renderTab(activeTab);
};

// ── Events from backend (Tauri emit) ──
listen("session-connected", (ev) => {
  const { tab, remote, remote_ssid, incoming } = ev.payload;
  if (tab < TAB_COUNT) {
    // The client path sends base + ssid separately; the chat-listener path
    // sends an already-formatted call. fmtCall handles both.
    const who = fmtCall(remote, remote_ssid);
    tabs[tab].state = "connected";
    tabs[tab].remote = who;
    tabs[tab].ns = 0;
    tabs[tab].nr = 0;
    refreshTabBar();
    tabMsg(tab, "sys", `Connected to ${who}`);
    if (incoming) {
      // Another station dialed our callsign: flash the tab and ding, but do
      // NOT steal focus — the operator may be mid-QSO on another tab.
      flashTab(tab);
      playSound(settings.soundConnect, settings.soundVolume);
    }
  }
});

// Remote rang the bell (:BELL / :RING) on a direct-chat tab.
listen("chat-bell", (ev) => {
  const { tab } = ev.payload;
  if (tab >= TAB_COUNT) return;
  tabMsg(tab, "sys", "*** BELL ***");
  if (tab !== activeTab) flashTab(tab);
  playSound(settings.soundBell, settings.soundVolume);
});

listen("session-disconnected", (ev) => {
  const { tab, reason = "Disconnected" } = ev.payload;
  if (tab < TAB_COUNT) {
    tabs[tab].state = "disconnected";
    tabs[tab].remote = "";
    refreshTabBar();
    tabMsg(tab, "sys", reason);
    if (retryTimer) { clearInterval(retryTimer); retryTimer = null; }
    retryIndicator.className = "retry-indicator";
  }
});

listen("session-iframe", (ev) => {
  const { tab, text } = ev.payload;
  if (tab >= TAB_COUNT) return;
  const norm = text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  if (norm.trimEnd() === tabs[tab].lastSentText) {
    tabs[tab].lastSentText = null;
    return;
  }
  tabs[tab].lastSentText = null;
  const t = tabs[tab];
  if (t) {
    const last = t.msgs[t.msgs.length - 1];
    if (last && last.dir === "rx") {
      last.text += norm;
      if (tab === activeTab) renderTab(tab);
    } else {
      tabMsg(tab, "rx", norm);
    }
  }
});

listen("session-sent", (ev) => {
  const { tab, text } = ev.payload;
  if (tab < TAB_COUNT) {
    // A bare CR (empty line) shows as [CR] so the operator can see the byte
    // actually went out. Its echo from the node is suppressed by storing ""
    // as the last sent text — the node answers a CR with CR alone.
    const bare = String(text).replace(/[\r\n]/g, "").trim() === "";
    tabs[tab].lastSentText = bare ? "" : text;
    tabMsg(tab, "tx", bare ? "[CR]" : text);
  }
});

listen("ui-sent", (ev) => {
  const { dest, text, radio_header, raw_kiss } = ev.payload;
  const callsign = settings.callsign || "N0CALL";
  ingestUnproto(callsign, dest, text, timeStr(), "UI+", radio_header || "", raw_kiss || "", true);
});

listen("session-connecting", (ev) => {
  const { tab, remote } = ev.payload;
  if (tab < TAB_COUNT) {
    tabs[tab].state = "connecting";
    tabs[tab].remote = remote;
    refreshTabBar();
  }
});

listen("unproto-frame", (ev) => {
  const { source, dest, info, frame_type, radio_header, raw_kiss_data, sent } = ev.payload;
  ingestUnproto(source, dest, info, timeStr(), frame_type || "UI-", radio_header || "", raw_kiss_data || "", !!sent);
});

listen("tnc-connected", (ev) => {
  if (conn && conn.id === ev.payload.id) {
    conn.cx = true;
    renderEndpointBadge();
    setConnStatus("connected", "Connected");
    setConnectBtn("Disconnect", "disconnect");
    hostEl.disabled = true;
    portEl.disabled = true;
    sendBtn.disabled = false;
    unprotoSend.disabled = false;
    return;
  }
  // Either the backend opened this link on its own (the page did not dial it),
  // or it re-dialled and the id changed under us. Both mean the page's cached
  // id is stale, so re-adopt from the backend rather than keeping a dead id.
  syncWithBackend();
});

listen("tnc-disconnected", (ev) => {
  const p = ev.payload || {};
  const addr = p.port ? `${p.host}:${p.port}` : p.host || "";
  // An operator Disconnect is the backend's event too: it used to be silent, so
  // the monitor showed nothing and a second tab kept saying "Connected". One
  // event, every viewer, one message.
  if (p.reason === "operator") {
    const msg = p.kiss_exit
      ? `TNC link closed — ${addr} (KISS mode DISABLED; the TNC is back at its command prompt)`
      : `TNC link closed — ${addr}`;
    if (conn) renderLinkDown(msg);
    else tabMsg(activeTab, "sys", msg);
    return;
  }
  if (!conn || conn.id !== p.id) return;
  // The backend marked the link down on its own. Do NOT call kiss_disconnect:
  // that sends the KISS exit sequence to a serial TNC (taking it out of KISS)
  // and latches auto-connect off. Render the truth and let the backend's
  // supervisor re-dial.
  renderLinkDown("TNC link down — the server is managing the connection.");
});

// ── Retry / ACK indicator ──
const retryIndicator = $("#retry-indicator");
let retryTimer = null;
listen("session-retry", (ev) => {
  const { tab, retry, max, text, t1_ms } = ev.payload;
  if (tab !== activeTab) return;
  retryIndicator.textContent = "\u23F3 Retry " + retry + "/" + max + ": " + esc(text || "").slice(0, 40) + ((text || "").length > 40 ? "..." : "") + " (" + (t1_ms / 1000).toFixed(1) + "s)";
  retryIndicator.className = "retry-indicator show";
  retryIndicator.style.color = retry >= 3 ? "#ff6600" : retry >= 2 ? "#cccc00" : "#00cc00";
  if (retryTimer) clearInterval(retryTimer);
  let count = t1_ms / 1000;
  retryTimer = setInterval(() => {
    count -= 0.1;
    if (count <= 0) {
      clearInterval(retryTimer);
      retryTimer = null;
      retryIndicator.textContent = retryIndicator.textContent.replace(/\(\d+\.\d+s\)/, "(0.0s)");
      return;
    }
    retryIndicator.textContent = retryIndicator.textContent.replace(/\(\d+\.\d+s\)/, `(${Math.max(0, count).toFixed(1)}s)`);
  }, 100);
});
listen("session-ack", (ev) => {
  const { tab } = ev.payload;
  if (tab === activeTab) {
    retryIndicator.textContent = "\u2713 ACK";
    retryIndicator.className = "retry-indicator show";
    retryIndicator.style.color = "#006600";
    setTimeout(() => { retryIndicator.className = "retry-indicator"; }, 2000);
  }
  if (retryTimer) { clearInterval(retryTimer); retryTimer = null; }
});

// ── Window state persistence ──
let winStateTimer = null;
async function saveWindowStateDebounced() {
  // Browser mode: there is no window on the server to remember.
  if (isWeb) return;
  if (winStateTimer) clearTimeout(winStateTimer);
  winStateTimer = setTimeout(async () => {
    try {
      const win = getCurrentWindow();
      if (await win.isMaximized()) {
        await invoke("save_window_state", { width: 0, height: 0, x: 0, y: 0, maximized: true });
      } else {
        const size = await win.outerSize();
        // A minimized/hidden window can report 0x0; persisting that hides the
        // window on the next launch, so skip the save in that case.
        if (size.width < 400 || size.height < 300) return;
        const pos = await win.outerPosition();
        await invoke("save_window_state", { width: size.width, height: size.height, x: pos.x, y: pos.y, maximized: false });
      }
    } catch (e) {}
  }, 1000);
}
if (!isWeb) {
  const currentWindow = getCurrentWindow();
  currentWindow.onResized(() => saveWindowStateDebounced());
  currentWindow.onMoved(() => saveWindowStateDebounced());
}

// ── Misc UI wiring ──
fullscreenBtn.onclick = () => document.fullscreenElement ? document.exitFullscreen() : document.documentElement.requestFullscreen();
$("#help-btn").onclick = () => $("#help-overlay").classList.add("open");
$("#close-help").onclick = () => $("#help-overlay").classList.remove("open");
$("#help-overlay").onclick = (e) => { if (e.target === $("#help-overlay")) $("#help-overlay").classList.remove("open"); };

// Tab switching
function selectTab(idx) {
  activeTab = idx;
  modeTabs.forEach((e, n) => e.classList.toggle("active", n === idx));
  renderTab(idx);
}
modeTabs.forEach((t, e) => (t.onclick = () => selectTab(e)));

// Left panel drag-resize
let dragging = false;
divider.onmousedown = (e) => {
  dragging = true;
  divider.classList.add("active");
  document.body.style.cursor = "col-resize";
};
document.onmousemove = (e) => {
  if (!dragging) return;
  const lp = document.getElementById("left-panel");
  const x = e.clientX;
  lp.style.width = Math.max(250, Math.min(x - 2, window.innerWidth - 350)) + "px";
  lp.style.flex = "none";
};
document.onmouseup = () => {
  if (dragging) {
    dragging = false;
    divider.classList.remove("active");
    document.body.style.cursor = "";
  }
};

// ── App version ──
// Injected at build time by vite from package.json (`define: __APP_VERSION__`),
// then overridden by Tauri's own bundle version, which is compiled from
// Cargo.toml. No version literal lives in the HTML or JS.
const APP_VERSION = typeof __APP_VERSION__ === "string" ? __APP_VERSION__ : "";

function stampAppVersion() {
  const set = (v) => {
    const el = document.getElementById("help-version");
    if (el && v) el.textContent = "v" + v;
  };
  set(APP_VERSION);
  try {
    if (window.__TAURI__ && __TAURI__.app && __TAURI__.app.getVersion) {
      __TAURI__.app.getVersion().then(set).catch(() => {});
    }
  } catch (e) {}
}

// ── Init ──
initSound();
stampAppVersion();
setConnStatus("idle", "Disconnected");
sendBtn.disabled = true;
unprotoSend.disabled = true;
selectTab(0);
renderTab(activeTab);
hostEl.focus();