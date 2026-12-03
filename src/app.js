// K2K Packet Desktop — command line, misc UI wiring, app version and init.
// This is the last module in the tree: everything it imports is already up.

import { $, composeIn, connCmd, divider, fullscreenBtn, hostEl, modeTabs, sendBtn, setConnStatus, state, unprotoSend, viaInput } from "./app/core.js";
import { refreshTabBar, renderTab, tabMsg } from "./app/render.js";
// Side-effect imports: these modules register their own listeners and wire
// their own controls at import time. Order matters — core, then the pieces
// that only read state, then the event listeners, then this entry module.
import "./app/unproto.js";
import "./app/backend.js";
import "./app/settings.js";
import "./app/connection.js";
import "./app/events.js";
import { resetHistoryNav } from "./history.js";
import { initSound } from "./sound.js";
// DOM wiring for every control that used to carry an inline handler.
import "./app/wire.js";
import { invoke } from "./transport.js";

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

export async function handleCommand() {
  const text = composeIn.value.trim();
  const via = viaInput.value.trim();

  // Empty line = one bare CR (0x0D). On a live connected tab that is a real
  // command, not a no-op: Kantronics KNet nodes only print their prompt after
  // a CR, and a KPC3 node aborts a pending connect when it sees one. The
  // backend's normalize_linpac_text() turns "" into exactly one 0x0D byte, and
  // session-sent renders it as [CR].
  if (!text) {
    if (state.conn && state.conn.cx && state.tabs[state.activeTab].state === "connected") {
      try {
        await invoke(connCmd("ax25_send_iframe", "agw_send_data"), {
          connId: state.conn.id,
          tab: state.activeTab,
          text: "\r",
        });
      } catch (err) {
        tabMsg(state.activeTab, "sys", "Send failed: " + err);
      }
      composeIn.value = "";
    }
    return;
  }

  // :c CALLSIGN [via ...] — open a connected-mode session
  if (text.match(/^:c /i)) {
    const target = text.slice(3).trim().split(/\s+/)[0];
    if (!target || !state.conn || !state.conn.cx) {
      tabMsg(state.activeTab, "sys", "Not connected to TNC");
      composeIn.value = "";
      return;
    }
    const parts = target.split("-");
    const remoteBase = parts[0].toUpperCase();
    const ssid = (parts.length > 1 && parseInt(parts[1])) || 0;
    tabMsg(state.activeTab, "sys", `Connecting to ${target}${via ? " via " + via : ""}...`);
    state.tabs[state.activeTab].state = "connecting";
    state.tabs[state.activeTab].remote = target;
    state.tabs[state.activeTab].remoteSsid = ssid;
    state.tabs[state.activeTab].digis = via ? via.split(/\s+/).map((k) => k.trim().toUpperCase()).filter(Boolean) : [];
    refreshTabBar();
    try {
      await invoke(connCmd("ax25_connect", "agw_ax25_connect"), { connId: state.conn.id, tab: state.activeTab, remote: remoteBase, remoteSsid: ssid, via });
    } catch (err) {
      tabMsg(state.activeTab, "sys", "Connect failed: " + err);
      state.tabs[state.activeTab].state = "disconnected";
      refreshTabBar();
    }
    composeIn.value = "";
    resetHistoryNav("compose-in");
    return;
  }

  // :d — disconnect current session
  if (/^:d$/i.test(text)) {
    if (state.tabs[state.activeTab].state === "connected" || state.tabs[state.activeTab].state === "connecting") {
      tabMsg(state.activeTab, "sys", "Disconnecting...");
      try {
        await invoke(connCmd("ax25_disconnect", "agw_disconnect"), { connId: state.conn.id, tab: state.activeTab });
      } catch (err) {
        tabMsg(state.activeTab, "sys", "Disconnect failed: " + err);
      }
      state.tabs[state.activeTab].state = "disconnected";
      state.tabs[state.activeTab].remote = "";
      refreshTabBar();
    }
    composeIn.value = "";
    return;
  }

  if (!state.conn || !state.conn.cx) {
    tabMsg(state.activeTab, "sys", "Not connected");
    return;
  }
  if (state.tabs[state.activeTab].state !== "connected") {
    tabMsg(state.activeTab, "sys", "Not connected to any station. Use :c CALLSIGN");
    composeIn.value = "";
    return;
  }

  state.tabs[state.activeTab].lastSentText = text;
  try {
    await invoke(connCmd("ax25_send_iframe", "agw_send_data"), { connId: state.conn.id, tab: state.activeTab, text });
    composeIn.value = "";
  } catch (err) {
    tabMsg(state.activeTab, "sys", "Send failed: " + err);
  }
}

sendBtn.onclick = () => handleCommand();


// ── Misc UI wiring ──
fullscreenBtn.onclick = () => document.fullscreenElement ? document.exitFullscreen() : document.documentElement.requestFullscreen();
$("#help-btn").onclick = () => $("#help-overlay").classList.add("open");
$("#close-help").onclick = () => $("#help-overlay").classList.remove("open");
$("#help-overlay").onclick = (e) => { if (e.target === $("#help-overlay")) $("#help-overlay").classList.remove("open"); };

// Tab switching
export function selectTab(idx) {
  state.activeTab = idx;
  modeTabs.forEach((e, n) => e.classList.toggle("active", n === idx));
  renderTab(idx);
}
modeTabs.forEach((t, e) => (t.onclick = () => selectTab(e)));

// Left panel drag-resize
divider.onmousedown = (e) => {
  state.dragging = true;
  divider.classList.add("active");
  document.body.style.cursor = "col-resize";
};
document.onmousemove = (e) => {
  if (!state.dragging) return;
  const lp = document.getElementById("left-panel");
  const x = e.clientX;
  lp.style.width = Math.max(250, Math.min(x - 2, window.innerWidth - 350)) + "px";
  lp.style.flex = "none";
};
document.onmouseup = () => {
  if (state.dragging) {
    state.dragging = false;
    divider.classList.remove("active");
    document.body.style.cursor = "";
  }
};

// ── App version ──
// Injected at build time by vite from package.json (`define: __APP_VERSION__`),
// then overridden by Tauri's own bundle version, which is compiled from
// Cargo.toml. No version literal lives in the HTML or JS.
export const APP_VERSION = typeof __APP_VERSION__ === "string" ? __APP_VERSION__ : "";

export function stampAppVersion() {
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
renderTab(state.activeTab);
hostEl.focus();
