// K2K Packet Desktop — backend ownership of the TNC link. The page is a
// viewer: it asks the service what link is up and adopts it; it never dials.

import { $, hostEl, isSerial, portEl, sendBtn, setConnStatus, state, unprotoSend } from "./core.js";
import { renderEndpointBadge, setConnectBtn, tabMsg } from "./render.js";
import { invoke } from "../transport.js";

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
export function backendState() {
  return invoke("connection_snapshot")
    .then((list) => ({ connections: list }))
    .catch(() => null);
}

export function configuredTarget() {
  if (isSerial()) return { device: (state.settings.serialPort || "").trim() };
  return { host: (state.settings.host || "").trim(), port: Number(state.settings.port) || 0 };
}

export function endpointMatches(live, target) {
  const proto = String(live.protocol || "").toUpperCase();
  if (proto === "SERIAL" || target.device !== undefined) {
    return live.host === target.device;
  }
  return live.host === target.host && Number(live.port) === Number(target.port);
}

export function adoptExistingConnection(target) {
  const t = target || configuredTarget();
  return backendState().then((st) => adoptFromList(st && st.connections, t));
}

// Ask the backend for its state and render it. Called at page load and when
// the backend reports a link it opened by itself.
export function syncWithBackend() {
  return backendState().then((st) => {
    if (!st) return false;
    if (adoptFromList(st.connections, configuredTarget())) return true;
    // Nothing up for our endpoint: say so plainly instead of showing a stale
    // "Connected" from an earlier tab or an earlier link.
    if (!state.conn) {
      renderEndpointBadge();
      setConnStatus("idle", "Disconnected");
      setConnectBtn("Connect");
      sendBtn.disabled = true;
      unprotoSend.disabled = true;
    }
    return false;
  });
}

export function adoptFromList(list, target) {
  const t = target || configuredTarget();
  const live = (list || []).find((c) => c.connected && endpointMatches(c, t));
  if (!live) return false;
  // Already showing this exact link (page load + tnc-connected both sync): do
  // not repeat the "Showing the server's live TNC link" line.
  if (state.conn && state.conn.id === live.id) return true;
  const liveIsSerial = String(live.protocol || "").toUpperCase() === "SERIAL";
  state.conn = {
    id: live.id,
    host: live.host,
    port: live.port,
    cx: true,
    proto: liveIsSerial ? "KISS-SERIAL" : state.settings.protocol,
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
    state.activeTab,
    "sys",
    liveIsSerial
      ? "Showing the server's live TNC link: " + live.host
      : "Showing the server's live TNC link: " + live.host + ":" + live.port
  );
  // Live AX.25 sessions the backend is holding (e.g. a board user mid-call)
  // are part of the app's status too, so name them rather than showing an
  // empty tab bar.
  // The snapshot's connection entries carry `tabs` at the top level (see
  // connections_json); `state.tabs` does not exist and threw here, aborting
  // every adopt that had a live session.
  (live.tabs || []).forEach((t2) => {
    tabMsg(state.activeTab, "sys", `C${(t2.tab || 0) + 1} is already ${t2.state} with ${t2.remote || "?"}`);
  });
  return true;
}
