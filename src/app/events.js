// K2K Packet Desktop — backend events: Tauri emit listeners (session-*,
// tnc-*, unproto-frame, ui-sent), the retry/ACK indicator, and window-state
// persistence.

import { syncWithBackend } from "./backend.js";
import { renderLinkDown } from "./connection.js";
import { $, TAB_COUNT, esc, hostEl, portEl, sendBtn, setConnStatus, state, unprotoSend } from "./core.js";
import { flashTab, fmtCall, refreshTabBar, renderEndpointBadge, renderTab, setConnectBtn, tabMsg } from "./render.js";
import { ingestUnproto, timeStr } from "./unproto.js";
import { playSound } from "../sound.js";
import { invoke, isWeb, listen } from "../transport.js";
import { getCurrentWindow } from "@tauri-apps/api/window";

// ── Events from backend (Tauri emit) ──
listen("session-connected", (ev) => {
  const { tab, remote, remote_ssid, incoming } = ev.payload;
  if (tab < TAB_COUNT) {
    // The client path sends base + ssid separately; the chat-listener path
    // sends an already-formatted call. fmtCall handles both.
    const who = fmtCall(remote, remote_ssid);
    state.tabs[tab].state = "connected";
    state.tabs[tab].remote = who;
    state.tabs[tab].ns = 0;
    state.tabs[tab].nr = 0;
    refreshTabBar();
    tabMsg(tab, "sys", `Connected to ${who}`, ev.ts);
    // A successful connect ends any SABM retry countdown.
    if (state.retryTimer) { clearInterval(state.retryTimer); state.retryTimer = null; }
    retryIndicator.className = "retry-indicator";
    if (incoming) {
      // Another station dialed our callsign: flash the tab and ding, but do
      // NOT steal focus — the operator may be mid-QSO on another tab.
      flashTab(tab);
      playSound(state.settings.soundConnect, state.settings.soundVolume);
    }
  }
});

// Remote rang the bell (:BELL / :RING) on a direct-chat tab.
listen("chat-bell", (ev) => {
  const { tab } = ev.payload;
  if (tab >= TAB_COUNT) return;
  tabMsg(tab, "sys", "*** BELL ***", ev.ts);
  if (tab !== state.activeTab) flashTab(tab);
  playSound(state.settings.soundBell, state.settings.soundVolume);
});

listen("session-disconnected", (ev) => {
  const { tab, reason = "Disconnected" } = ev.payload;
  if (tab < TAB_COUNT) {
    state.tabs[tab].state = "disconnected";
    state.tabs[tab].remote = "";
    refreshTabBar();
    tabMsg(tab, "sys", reason, ev.ts);
    if (state.retryTimer) { clearInterval(state.retryTimer); state.retryTimer = null; }
    retryIndicator.className = "retry-indicator";
  }
});

listen("session-iframe", (ev) => {
  const { tab, text } = ev.payload;
  if (tab >= TAB_COUNT) return;
  const norm = text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  if (norm.trimEnd() === state.tabs[tab].lastSentText) {
    state.tabs[tab].lastSentText = null;
    return;
  }
  state.tabs[tab].lastSentText = null;
  const t = state.tabs[tab];
  if (t) {
    const last = t.msgs[t.msgs.length - 1];
    if (last && last.dir === "rx") {
      last.text += norm;
      if (tab === state.activeTab) renderTab(tab);
    } else {
      tabMsg(tab, "rx", norm, ev.ts);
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
    state.tabs[tab].lastSentText = bare ? "" : text;
    tabMsg(tab, "tx", bare ? "[CR]" : text, ev.ts);
  }
});

listen("ui-sent", (ev) => {
  const { dest, text, radio_header, raw_kiss } = ev.payload;
  const callsign = state.settings.callsign || "N0CALL";
  ingestUnproto(callsign, dest, text, ev.ts || timeStr(), "UI+", radio_header || "", raw_kiss || "", true);
});

listen("session-connecting", (ev) => {
  const { tab, remote } = ev.payload;
  if (tab < TAB_COUNT) {
    state.tabs[tab].state = "connecting";
    state.tabs[tab].remote = remote;
    refreshTabBar();
  }
});

listen("unproto-frame", (ev) => {
  const { source, dest, info, frame_type, radio_header, raw_kiss_data, sent } = ev.payload;
  ingestUnproto(source, dest, info, ev.ts || timeStr(), frame_type || "UI-", radio_header || "", raw_kiss_data || "", !!sent);
});

listen("tnc-connected", (ev) => {
  if (state.conn && state.conn.id === ev.payload.id) {
    state.conn.cx = true;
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
    if (state.conn) renderLinkDown(msg);
    else tabMsg(state.activeTab, "sys", msg, ev.ts);
    return;
  }
  if (!state.conn || state.conn.id !== p.id) return;
  // The backend marked the link down on its own. Do NOT call kiss_disconnect:
  // that sends the KISS exit sequence to a serial TNC (taking it out of KISS)
  // and latches auto-connect off. Render the truth and let the backend's
  // supervisor re-dial.
  renderLinkDown("TNC link down — the server is managing the connection.");
});

// ── Retry / ACK indicator ──
export const retryIndicator = $("#retry-indicator");
listen("session-retry", (ev) => {
  const { tab, retry, max, text, t1_ms } = ev.payload;
  if (tab !== state.activeTab) return;
  retryIndicator.textContent = "\u23F3 Retry " + retry + "/" + max + ": " + esc(text || "").slice(0, 40) + ((text || "").length > 40 ? "..." : "") + " (" + (t1_ms / 1000).toFixed(1) + "s)";
  retryIndicator.className = "retry-indicator show";
  retryIndicator.style.color = retry >= 3 ? "#ff6600" : retry >= 2 ? "#cccc00" : "#00cc00";
  if (state.retryTimer) clearInterval(state.retryTimer);
  let count = t1_ms / 1000;
  state.retryTimer = setInterval(() => {
    count -= 0.1;
    if (count <= 0) {
      clearInterval(state.retryTimer);
      state.retryTimer = null;
      retryIndicator.textContent = retryIndicator.textContent.replace(/\(\d+\.\d+s\)/, "(0.0s)");
      return;
    }
    retryIndicator.textContent = retryIndicator.textContent.replace(/\(\d+\.\d+s\)/, `(${Math.max(0, count).toFixed(1)}s)`);
  }, 100);
});
listen("session-ack", (ev) => {
  const { tab } = ev.payload;
  if (tab === state.activeTab) {
    retryIndicator.textContent = "\u2713 ACK";
    retryIndicator.className = "retry-indicator show";
    retryIndicator.style.color = "#006600";
    setTimeout(() => { retryIndicator.className = "retry-indicator"; }, 2000);
  }
  if (state.retryTimer) { clearInterval(state.retryTimer); state.retryTimer = null; }
});

// ── Window state persistence ──
export async function saveWindowStateDebounced() {
  // Browser mode: there is no window on the server to remember.
  if (isWeb) return;
  if (state.winStateTimer) clearTimeout(state.winStateTimer);
  state.winStateTimer = setTimeout(async () => {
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
