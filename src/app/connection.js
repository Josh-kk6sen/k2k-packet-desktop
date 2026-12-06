// K2K Packet Desktop — Connect/Disconnect: the operator-initiated link
// lifecycle, the AGWPE registration watchdog, and the k2k* accessors that
// tnc-console.js and protocol.js import.

import { adoptExistingConnection, backendState } from "./backend.js";
import { $, TAB_COUNT, composeIn, connCmd, connectBtn, hostEl, isAgw, isSerial, portEl, sendBtn, setConnStatus, settingsBtn, state, unprotoSend } from "./core.js";
import { refreshTabBar, renderEndpointBadge, setConnectBtn, tabMsg } from "./render.js";
import { invoke, listen } from "../transport.js";

// ── Connect / disconnect ──
export async function disconnectTnc() {
  if (!state.conn) return;
  // Ask the backend to take down whatever link is up, NOT a cached id. The
  // page is a viewer: if the supervisor re-dialled after a reader failure, the
  // backend's id has changed and an id-addressed disconnect fails with
  // "Connection not found" — the old code swallowed that and showed
  // "Disconnected" while the service kept the TNC link open.
  let closeErr = null;
  let report = null;
  try {
    report = await invoke("disconnect_link");
  } catch (e) {
    closeErr = String(e && e.message ? e.message : e);
  }
  // The backend verifies the teardown itself and hands back what is still up,
  // so one round trip answers "did it actually go down". Only read the state
  // again when the call failed or returned nothing usable (a transport error,
  // or a backend that predates the report) — that second read is the fallback,
  // not the primary check.
  let stillUp = false;
  if (report && Array.isArray(report.still_up)) {
    stillUp = report.still_up.length > 0;
  } else {
    try {
      const st = await backendState();
      stillUp = !!(st && st.connections && st.connections.some((c) => c.connected));
    } catch (e) {}
  }
  if (stillUp) {
    tabMsg(state.activeTab, "sys",
      "Disconnect FAILED — the service still holds the TNC link" +
      (closeErr ? " (" + closeErr + ")" : "") + ". The link is still up.");
    setConnStatus("connected", "Connected");
    setConnectBtn("Disconnect", "disconnect");
    return;
  }
  // The backend's tnc-disconnected event carries the message for the monitor,
  // so the transcript line is written once, in one place. One teardown render
  // for both "operator closed it" and "the backend lost it": renderLinkDown
  // is idempotent and tolerates the event having already nulled `conn`.
  renderLinkDown();
}

// Backend-driven link loss (or a link the server closed under us): update the
// UI only. Deliberately does NOT invoke a disconnect command.
export function renderLinkDown(message) {
  state.conn = null;
  clearTimeout(state.agwRegTimer);
  renderEndpointBadge();
  setConnStatus("idle", "Disconnected");
  sendBtn.disabled = true;
  unprotoSend.disabled = true;
  setConnectBtn("Connect");
  hostEl.disabled = false;
  portEl.disabled = false;
  for (let i = 0; i < TAB_COUNT; i++) {
    state.tabs[i].state = "disconnected";
    state.tabs[i].remote = "";
  }
  refreshTabBar();
  if (message) tabMsg(state.activeTab, "sys", message);
}

// tnc-console.js is a separate module: it needs to know whether a live
// connection already owns the serial port, and needs the same teardown the
// Disconnect button uses (disconnect_link, which also takes the TNC out of
// KISS for a serial link).
// The console module also needs the configured target (it must work when the
// Settings modal has never been opened, where its inputs are still empty) and a
// way to write to the visible session log.
export function k2kSerialTarget() {
  return {
    device: (state.settings.serialPort || "").trim(),
    baud: Number(state.settings.baud) || 9600,
    initKiss: state.settings.tncInitKiss !== false,
  };
}
export function k2kLogSystem(text) { tabMsg(state.activeTab, "sys", text); }
// Switching back to a TCP transport must restore the IP the user had, not
// whatever the serial widgets last displayed.
export function k2kSavedEndpoint() {
  return {
    protocol: state.settings.protocol || "",
    host: (state.settings.host || "").trim(),
    port: Number(state.settings.port) || 0,
  };
}

export const k2kSerialSession = {
  // Only a serial session holds the port; a socket session must not block the console.
  isConnected: function () { return !!state.conn && isSerial(); },
  // Read the saved setting, not the checkbox: the widget only reflects it once
  // Settings has populated, and its HTML default is not the user's choice.
  inKiss: function () {
    return !!state.conn && isSerial() && state.settings.tncInitKiss !== false;
  },
  disconnect: disconnectTnc,
};

export async function connectTnc() {
  const serial = isSerial();
  // The OpenTNC protocol entry: a serial transport whose mode (AGWPE/KISS) the
  // app applies itself on connect and reverts on disconnect.
  const openTnc = !state.conn && state.settings.protocol === "OPENTNC";
  const openMode = state.settings.openTncMode || "AGWPE";
  const hostv = serial ? (state.settings.serialPort || "").trim() : hostEl.value.trim() || "";
  const portv = serial
    ? Number(state.settings.baud) || 9600
    : parseInt(portEl.value) || 8001;
  const callsign = (state.settings.callsign || "").trim();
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
    state.conn = {
      id,
      host: hostv,
      port: portv,
      cx: false,
      proto: serial ? (openTnc ? "OPENTNC" : "KISS-SERIAL") : state.settings.protocol,
      openMode: openTnc ? openMode : undefined,
    };
    if (openTnc) {
      // Serial OpenTNC: the backend opens the device, sends the setup command
      // for the chosen mode (AGWPE NOW / KISS NOW), and reverts on disconnect.
      await invoke("connect_opentnc", {
        id,
        label: base,
        device: hostv,
        baud: Number(portv) || 9600,
        callsign: base,
        ssid,
        mode: openMode,
      });
    } else if (serial) {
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
        enterKiss: state.settings.tncInitKiss !== false,
      });
    } else {
      await invoke(connCmd("kiss_connect", "agw_connect"), { id, label: base, host: hostv, port: portv, callsign: base, ssid });
    }
    state.conn.cx = true;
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
    tabMsg(state.activeTab, "sys", openTnc
      ? `OpenTNC connected on ${hostv} (${openMode})`
      : serial
      ? `TNC connected to ${hostv} at ${portv} baud (KISS)`
      : "TNC connected to " + hostv + ":" + portv);
    if (openTnc) {
      tabMsg(state.activeTab, "sys", openMode === "AGWPE"
        ? "OpenTNC AGWPE mode — the TNC keeps its own PBBS, digipeating and beacons; Disconnect reverts it to command mode"
        : "OpenTNC KISS mode — modem only: the TNC's own PBBS, digipeating and beacons are off while connected");
    } else if (serial) {
      tabMsg(state.activeTab, "sys", state.settings.tncInitKiss !== false
        ? "KISS mode ENABLED — the TNC is a modem only: PBBS, KA-Node, digipeating and beacons are off"
        : "KISS mode NOT set — the app assumed the TNC was already in KISS");
    }
    armAgwRegisterWatch(hostv, portv, callsign);
    // A serial session must NEVER be written into host/port: that is how
    // settings.host became "/dev/ttyUSB0" and port became 9600, which then
    // reappeared as the "IP" when the user switched back to a TCP transport.
    state.settings.callsign = callsign;
    if (serial) {
      state.settings.serialPort = hostv;
      state.settings.baud = Number(portv) || 9600;
    } else {
      state.settings.host = hostv;
      state.settings.port = portv;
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
    tabMsg(state.activeTab, "sys", msg);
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

export function armAgwRegisterWatch(host, port, call) {
  clearTimeout(state.agwRegTimer);
  if (!isAgw()) return;
  state.agwRegTimer = setTimeout(() => {
    if (!(state.conn && state.conn.cx) || !isAgw()) return;
    tabMsg(
      state.activeTab,
      "sys",
      `Connected to ${host}:${port} (AGWPE), but the TNC never confirmed registering ${call}. If that port is a KISS port, set Protocol to KISS (8001).`
    );
  }, 6000);
}

listen("system-message", (ev) => {
  const text = String((ev.payload && ev.payload.text) || "");
  if (/AGW registered/i.test(text)) clearTimeout(state.agwRegTimer);
});

// Single-flight guard: a second Connect click must not spawn another backend
// session while the first is still opening.

connectBtn.onclick = async () => {
  if (state.conn && state.conn.cx) { await disconnectTnc(); return; }
  if (state.connecting) return;
  state.connecting = true;
  try { await connectTnc(); }
  finally { state.connecting = false; }
};
