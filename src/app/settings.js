// K2K Packet Desktop — settings: load/save, font+theme application, the
// declarative Settings modal field spec, and the settings overlay wiring.

import { syncWithBackend } from "./backend.js";
import { $, DEFAULT_SETTINGS, divider, hostEl, isSerial, portEl, settingsBtn, settingsOverlay, state, unprotoTo, unprotoVia } from "./core.js";
import { renderEndpointBadge, renderTab, sizeConnectBtn } from "./render.js";
import { renderUnproto, syncViaRevState } from "./unproto.js";
import { applyProtocolDefaults, populateSerialPorts } from "../protocol.js";
import { playSound } from "../sound.js";
import { invoke } from "../transport.js";

// ── Settings load / save ──
// Mirror of the Rust-side migration in settings.rs: stored font fields can be
// legacy absolute px (≤0.11.17) or the experiment-round offsets. Normalize so
// the browser preview (whose shim bypasses Rust) behaves exactly like the real
// app: app = absolute px 10-25 (old offset ≤5 → default 18); conn/unproto =
// offsets -5..+5 (legacy px p → offset p - base, so it renders the same).
export function normalizeFontSettings(s) {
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

export function applyFontsAndTheme() {
  // App Font Size is an absolute px base (10-25). The whole chrome (topbar,
  // buttons, badges, tabs, dialogs — everything not pane-specific) derives
  // from --app-font-size via em units. Connected-mode and Unproto panes are
  // OFFSETS (-5..+5) from that base: base 18 + -2 → 16px, and when the base
  // moves they ride along (base 20 + -2 → 18px). So one "bigness" knob
  // scales everything, and the two pane knobs fine-tune each pane relative
  // to it. Rendered sizes are clamped 8-30 so extreme combos stay legible.
  const BASE_DEFAULT = 18; // settings.rs default base px
  const clampPx = (v) => Math.min(30, Math.max(8, v));
  const base = Math.min(25, Math.max(10, state.settings.appFontSize || BASE_DEFAULT));
  const connPx = clampPx(base + (state.settings.connFontSize ?? -2));
  const unprotoPx = clampPx(base + (state.settings.unprotoFontSize ?? -2));
  const px = (v) => Math.round(v) + "px";
  document.documentElement.style.setProperty("--app-font-size", px(base));
  document.documentElement.style.setProperty("--conn-font-size", px(connPx));
  document.documentElement.style.setProperty("--unproto-font-size", px(unprotoPx));
  document.documentElement.setAttribute("data-theme", state.settings.theme === "dark" ? "" : state.settings.theme || "");
  // Live hints in the settings modal: offset → rendered px
  const hint = (id, offset, rendered) => {
    const el = document.getElementById(id);
    if (el) el.textContent = "(" + (offset > 0 ? "+" : "") + offset + " → " + rendered + "px)";
  };
  hint("conn-fontsize-hint", state.settings.connFontSize ?? -2, connPx);
  hint("unproto-fontsize-hint", state.settings.unprotoFontSize ?? -2, unprotoPx);
  // The connect-button width is measured text, so re-measure whenever the
  // app font size changes.
  sizeConnectBtn();
}

export function applyPanelVisibility() {
  const lp = document.getElementById("left-panel");
  const dv = document.getElementById("divider");
  if (lp) lp.style.display = state.settings.onlyUnproto ? "none" : "";
  if (dv) dv.style.display = state.settings.onlyUnproto ? "none" : "";
  // Protocol-dependent chrome. This must live here as well as in the Settings
  // modal's dropdown handler: an auto-connect start never touches that
  // dropdown, so deriving the console button from it alone left the button
  // invisible until Settings was opened once.
  const tc = document.getElementById("tnc-console-btn");
  if (tc) tc.style.display = isSerial() ? "" : "none";
}

export async function loadSettings() {
  try {
    const t = await invoke("load_settings");
    state.settings = normalizeFontSettings(t);
    syncProtocolLabel(state.settings.protocol);
    // Keep the hidden <select> in step too: it is what applyProtocolDefaults()
    // and fieldsCollect() read, and a stale value there is a trap waiting for
    // the next caller that runs before the Settings modal populates.
    const protoSel = document.getElementById("set-protocol");
    if (protoSel && state.settings.protocol) protoSel.value = state.settings.protocol;
    state.settings.unprotoColors = void 0;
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
    // The backend runs auto-connect itself (app::supervisor), so the page never
    // dials. It asks the server what it has and renders that; if the backend is
    // still dialling, the `tnc-connected` event brings it in. This runs with
    // auto-connect on or off — the page always shows the app's real status.
    setTimeout(syncWithBackend, 400);
    $("#u-dedup-btn").classList.toggle("active", state.settings.deduplicatePackets);
    $("#u-simple-btn").classList.toggle("active", state.settings.simpleUnproto);
    $("#u-only-btn").classList.toggle("active", state.settings.onlyUnproto);
    applyPanelVisibility();
  } catch (e) {
    state.settings = { ...DEFAULT_SETTINGS };
    $("#u-dedup-btn").classList.toggle("active", state.settings.deduplicatePackets);
    $("#u-simple-btn").classList.toggle("active", state.settings.simpleUnproto);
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
export const SETTING_FIELDS = [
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
    // The list is built by populateSerialPorts and is empty until the scan
    // returns, so assigning a path that is not (yet) an option would leave the
    // select blank and store "" — silently losing the saved port. Remembers the
    // wanted value and asks for a re-list containing it.
    push: (el, v) => {
      el.dataset.want = v || "";
      var known = Array.prototype.some.call(el.options, function (o) { return o.value === v; });
      if (v && !known) populateSerialPorts(v);
      else el.value = v || "";
    } },
  { id: "set-baud", key: "baud",
    pull: (el) => parseInt(el.value) || 9600,
    push: (el, v) => { el.value = String(v || 9600); } },
  { id: "set-tnc-init", key: "tncInitKiss",
    pull: (el) => el.checked,
    push: (el, v) => { el.checked = v !== false; } },
  // OpenTNC transport mode (AGWPE or KISS). The app runs the TNC setup on
  // connect and reverts on disconnect — no separate "enter … on connect" flag.
  { id: "set-open-tnc-mode", key: "openTncMode",
    pull: (el) => el.value || "AGWPE",
    push: (el, v) => { el.value = v || "AGWPE"; } },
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

export function fieldsPopulate(prefs) {
  SETTING_FIELDS.forEach((f) => {
    if (f.id === "set-mb-callsign") return;
    f.push($("#" + f.id), prefs[f.key]);
  });
  // Host/port come from the live connection only when the live transport is a
  // socket. For a serial TNC the display fields hold the device path and baud,
  // and copying those in here wrote them over the saved TCP endpoint on Save.
  const serialProto = prefs.protocol === "KISS-SERIAL" || prefs.protocol === "OPENTNC";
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
  applyProtocolDefaults(false);
}

// The collapsed protocol dropdown is a plain div, so it does not follow the
// hidden <select>. Without this it sits on whatever the HTML was authored with
// (AGWPE) until Settings is opened and populated.
export function syncProtocolLabel(proto) {
  const sel = document.getElementById("cs-protocol-selected");
  const text = sel && sel.querySelector(".cs-text");
  const opt = document.querySelector('.cs-opt[data-value="' + (proto || "") + '"]');
  if (text && opt) text.innerHTML = opt.innerHTML;
}

export function fieldsCollect(base) {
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
    if ((f.key === "host" || f.key === "port") && ($("#set-protocol").value === "KISS-SERIAL" || $("#set-protocol").value === "OPENTNC")) return;
    base[f.key] = f.pull($("#" + f.id));
  });
  return base;
}

// Settings modal: populate from settings when opened
settingsBtn.onclick = () => {
  const prefs = Object.keys(state.settings).length ? state.settings : { ...DEFAULT_SETTINGS };
  fieldsPopulate(prefs);
  settingsOverlay.classList.add("open");
  $("#u-dedup-btn").classList.toggle("active", state.settings.deduplicatePackets);
  $("#u-simple-btn").classList.toggle("active", state.settings.simpleUnproto);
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
  state.settings = base;
  applyFontsAndTheme();
  renderEndpointBadge();
  hostEl.value = state.settings.host;
  portEl.value = state.settings.port;
  hostEl.placeholder = "IP or hostname";
  try {
    await invoke("save_settings", { settings: state.settings });
    // Let the top-bar badges (PBBS, BEACON) re-read disk truth instead of
    // waiting for the next page load to notice the change.
    window.dispatchEvent(new CustomEvent("k2k-settings-saved"));
  } catch (e) {
    console.error("save failed", e);
  }
  $("#u-simple-btn").classList.toggle("active", state.settings.simpleUnproto);
  $("#u-dedup-btn").classList.toggle("active", state.settings.deduplicatePackets);
  settingsOverlay.classList.remove("open");
  renderUnproto();
  renderTab(state.activeTab);
};
