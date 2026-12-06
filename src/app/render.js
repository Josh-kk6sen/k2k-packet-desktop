// K2K Packet Desktop — rendering: status dot, session tabs, connect button,
// endpoint badge. Pure DOM work driven by the shared state object.

import { $, clockStr, connectBtn, esc, leftMsgs, modeTabs, state } from "./core.js";

// ── Left panel / session tab rendering ──
export function applyRawKissVisibility() {
  const raw = state.settings.rawKissDisplay;
  modeTabs.forEach((e) => (e.style.display = raw ? "none" : ""));
  $("#via-area").style.display = raw ? "none" : "";
  $("#compose").style.display = raw ? "none" : "";
}

export function renderTab(tabIndex) {
  applyRawKissVisibility();
  if (state.settings.rawKissDisplay) {
    leftMsgs.innerHTML = "";
    if (state.rawKissEntries.length === 0) {
      leftMsgs.innerHTML = '<div class="left-msg sys">Raw KISS mode enabled. Displaying full raw frames.</div>';
    } else {
      state.rawKissEntries.forEach((n) => {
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
  const t = state.tabs[tabIndex];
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
// `ts` is the time the backend emitted the event (HH:MM:SS), so a replayed
// transcript keeps the times it actually happened. Without it a page reload
// would relabel every line with the reload time.
export function tabMsg(tabIdx, dir, text, ts) {
  const t = state.tabs[tabIdx];
  if (!t) return;
  const stamp = ts ? String(ts).slice(0, 5) : clockStr();
  t.msgs.push({
    dir: dir,
    text: text,
    ts: stamp,
  });
  if (tabIdx === state.activeTab) renderTab(tabIdx);
}

// Format a station as CALL-SSID (SSID 0 shows as a bare callsign, the AX.25
// display convention). Used everywhere a station is labelled in the UI.
export function fmtCall(base, ssid) {
  const n = Number(ssid);
  return base && n > 0 ? `${base}-${n}` : base || "";
}

// refresh the tab-bar state dots + labels
export function refreshTabBar() {
  modeTabs.forEach((t, e) => {
    const st = state.tabs[e].state;
    const dot = t.querySelector(".conn-dot");
    const label = t.querySelector(".remote-label");
    dot.className = "conn-dot " + (st === "connected" ? "green" : st === "connecting" ? "yellow" : "gray");
    // The label is the station we are talking TO. The digipeater path is
    // context, not identity — it belongs in the tooltip, never in place of
    // the destination (a via-path connect used to read "- KBANN").
    label.textContent = st === "connected" ? " - " + state.tabs[e].remote : "";
    t.title =
      st === "connected" && state.tabs[e].digis && state.tabs[e].digis.length
        ? `${state.tabs[e].remote} via ${state.tabs[e].digis.join(" ")}`
        : "";
  });
}

// Flash a tab to signal activity on a tab the operator isn't looking at.
export function flashTab(tabIdx) {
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
export const CONNECT_BTN_LABELS = ["Connecting", "Disconnect", "Connect"];
export function sizeConnectBtn() {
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
export function setConnectBtn(label, cls) {
  connectBtn.textContent = label;
  connectBtn.className = cls || "";
}

// ── Top-bar endpoint badge ──
// Protocol on top, the endpoint it is actually talking to underneath (serial
// device path, or IP:port). A live connection wins over the saved settings, so
// an adopted backend link shows what is really open. Hidden entirely when the
// Settings toggle is off.
export const PROTOCOL_LABELS = {
  AGWPE: "TCP AGWPE",
  KISS: "TCP KISS",
  "KISS-SERIAL": "Serial KISS",
  OPENTNC: "OpenTNC",
};
export function renderEndpointBadge() {
  const badge = document.getElementById("endpoint-badge");
  if (!badge) return;
  if (state.settings.showEndpointBadge === false) {
    badge.classList.add("hidden");
    return;
  }
  badge.classList.remove("hidden");
  const proto = state.conn && state.conn.proto ? state.conn.proto : state.settings.protocol;
  const serial = proto === "KISS-SERIAL" || proto === "OPENTNC";
  const device = state.conn && state.conn.host ? state.conn.host : (state.settings.serialPort || "").trim();
  const host = state.conn && state.conn.host ? state.conn.host : (state.settings.host || "").trim();
  const port = state.conn && state.conn.port ? state.conn.port : Number(state.settings.port) || 0;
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
      ? device + " @ " + (Number(state.settings.baud) || 9600) + " baud"
      : host + ":" + port;
  }
  badge.title = (state.conn ? "Connected — " : "Configured — ") +
    (serial ? device : host + ":" + port);
}
