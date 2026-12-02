// K2K Packet Desktop — unproto monitor: ingest, dedup path merging, header
// rendering, the via-field helpers and the unproto send path.

import { $, clockStr, connCmd, divider, esc, phash, state, uClear, uCount, unprotoData, unprotoMsg, unprotoSend, unprotoStatus, unprotoTo, unprotoVia } from "./core.js";
import { renderTab } from "./render.js";
import { invoke } from "../transport.js";

// ── Unproto monitor ──
export function timeStr() {
  return clockStr(true);
}

export function ingestUnproto(src, dst, payload, ts, frameType, radioHeader, rawKiss, sent) {
  if (frameType === "DBG" && state.settings.debugTxEnabled === false) return;
  const t = ts || timeStr();
  state.unprotoFrames.push({ src, dst, payload, ts: t, frameType, radioHeader, rawKiss, sent });
  const max = state.settings.maxLines || 500;
  while (state.unprotoFrames.length > max) state.unprotoFrames.shift();
  if (state.settings.rawKissDisplay && rawKiss) {
    const header = radioHeader ? radioHeader.replace(/^radio:\s*(?:fm\s+)?/, t + " ") : `${t} ${src}${dst ? " to " + dst : ""} ${frameType || ""}`;
    state.rawKissEntries.push({ ts: t, header, hex: rawKiss, isSent: !!sent });
    while (state.rawKissEntries.length > max) state.rawKissEntries.shift();
    renderTab(state.activeTab);
  }
  scheduleRenderUnproto();
}

// ── Coalesced monitor render ─────────────────────────────────────────────
// Every arriving frame used to rebuild the whole pane synchronously: clear
// the container and re-create every row (up to maxLines = 500). That is
// quadratic in the number of frames, and it is what made a `--web` page take
// ~10 s to open: the server replays its recent event buffer to a new tab, so
// ~400 frames each triggered a full rebuild. Coalesce instead — mark dirty
// and rebuild once on the next animation frame, which renders a burst of any
// size for the cost of one pass. `renderUnproto()` stays synchronous for
// callers that need the DOM updated before they continue (settings changes,
// clear, tests).
let renderQueued = false;

export function scheduleRenderUnproto() {
  if (renderQueued) return;
  renderQueued = true;
  const flush = () => {
    if (!renderQueued) return;
    renderQueued = false;
    renderUnproto();
  };
  // rAF gives a paint-aligned render, but it is suspended for hidden tabs, so
  // a tab opened in the background (or a headless browser) would never render.
  // Race it against a short timer and let whichever fires first do the pass.
  const timer = setTimeout(flush, 32);
  if (typeof requestAnimationFrame === "function") {
    requestAnimationFrame(() => {
      clearTimeout(timer);
      flush();
    });
  }
}

// ── Clickable digi paths (unproto pane) ────────────────────────────────
// Normalize a TNC radio-header path into the app's via-field format:
// "KBETH,KELSO*" -> "KBETH KELSO" (uppercase, comma/space separated,
// has-been-repeated '*' markers dropped).
export function normViaPath(raw) {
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
export function viaSpan(raw, prefix) {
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
export function viaTokensFromHeader(hdr) {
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
export function mergeViaInto(entry, tokens) {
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
export function displayVia(entry, hdr) {
  if (state.settings.deduplicatePackets) {
    const merged = dedupViaText(entry);
    if (merged) return merged;
  }
  const m = String(hdr || "").match(/\bvia\s+(.+?)(?=\s+(?:ctl|len|pid)\b|$)/i);
  return m ? m[1].trim() : "";
}

export function dedupViaText(entry) {
  if (!entry.dedupVia || !entry.dedupVia.length) return "";
  return entry.dedupVia.map((c) => c.call + (c.star ? "*" : "")).join(",");
}

// ── Unproto header rendering ───────────────────────────────────────────
// A frame can arrive with a zeroed address field (six NUL bytes instead of a
// callsign) — a real on-air condition, not a decode error: Direwolf flags it
// as "Station address ... is empty!  This is not a valid AX.25 frame." The
// backend faithfully sends src/dst as "" for those.
export const MISSING_CALL = "??????";

// Callsign cell: escaped text, or Direwolf's own "??????" placeholder when the
// frame carried no callsign there. The nested span is what marks it as invalid
// (see `.u-header .h-missing`), so a blank never looks like a broken column.
export function callHtml(call) {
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
export function unprotoHeaderHtml(entry) {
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
  const viaHtml = state.settings.hideVia || !viaTxt.trim() ? "" : viaSpan(displayVia(entry, viaTxt), " via ");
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

export function renderUnproto() {
  renderQueued = false;   // this pass covers anything the scheduler had pending
  unprotoData.innerHTML = "";
  state.unprotoCount = 0;
  // Pre-pass: with dedup on, merge every duplicate copy's path knowledge into
  // the entry that will be displayed BEFORE rendering, so the retained entry
  // shows the accumulated stars on the very frame they arrive (a single-pass
  // merge would render the kept entry before its duplicates were seen).
  if (state.settings.deduplicatePackets) {
    const firstByKey = new Map();
    for (const f of state.unprotoFrames) {
      const k = f.src + "|" + f.dst + "|" + phash(f.payload);
      const first = firstByKey.get(k);
      if (first) mergeViaInto(first, viaTokensFromHeader(f.radioHeader));
      else firstByKey.set(k, f);
    }
  }
  const seen = new Set();   // dedup keys already rendered
  for (let idx = 0; idx < state.unprotoFrames.length; idx++) {
    const entry = state.unprotoFrames[idx];
    if (state.settings.simpleUnproto && state.settings.unprotoIgnoredDestinations) {
      const ignored = state.settings.unprotoIgnoredDestinations.toUpperCase().split(/[, ]+/).filter(Boolean);
      if (ignored.includes(entry.dst.toUpperCase())) continue;
    }
    if (state.settings.deduplicatePackets) {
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
      if (state.settings.simpleUnproto) {
        // Simple mode shows the full digi path (merged + starred when dedup
        // is on). Clicking loads exactly what is displayed.
        let uv = '<span class="h-via"></span>';
        if (!state.settings.hideVia && hdr) uv = viaSpan(displayVia(entry, hdr), " via ");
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
    state.unprotoCount++;
  }
  uCount.textContent = `(${state.unprotoCount})`;
  unprotoData.scrollTop = unprotoData.scrollHeight;
  const mxd = state.settings.maxLines || 500;
  while (unprotoData.children.length > mxd) {
    unprotoData.removeChild(unprotoData.firstChild);
    state.unprotoCount--;
    uCount.textContent = `(${state.unprotoCount})`;
  }
}

// Unproto toolbar toggles
$("#u-dedup-btn").onclick = async () => {
  state.settings.deduplicatePackets = !state.settings.deduplicatePackets;
  $("#u-dedup-btn").classList.toggle("active", state.settings.deduplicatePackets);
  const dd = document.querySelector("#set-dedup");
  if (dd) dd.checked = state.settings.deduplicatePackets;
  renderUnproto();
  savePathwayField("deduplicatePackets", state.settings.deduplicatePackets);
};
$("#u-simple-btn").onclick = async () => {
  state.settings.simpleUnproto = !state.settings.simpleUnproto;
  $("#u-simple-btn").classList.toggle("active", state.settings.simpleUnproto);
  const ds = document.querySelector("#set-simple-unproto");
  if (ds) ds.checked = state.settings.simpleUnproto;
  renderUnproto();
  const lp = document.getElementById("left-panel");
  const dv = document.getElementById("divider");
  if (lp) lp.style.display = state.settings.onlyUnproto ? "none" : "";
  if (dv) dv.style.display = state.settings.onlyUnproto ? "none" : "";
  savePathwayField("simpleUnproto", state.settings.simpleUnproto);
};
$("#u-only-btn").onclick = async () => {
  state.settings.onlyUnproto = !state.settings.onlyUnproto;
  $("#u-only-btn").classList.toggle("active", state.settings.onlyUnproto);
  const ds2 = document.querySelector("#set-only-unproto");
  if (ds2) ds2.checked = state.settings.onlyUnproto;
  const lp = document.getElementById("left-panel");
  const dv = document.getElementById("divider");
  if (lp) lp.style.display = state.settings.onlyUnproto ? "none" : "";
  if (dv) dv.style.display = state.settings.onlyUnproto ? "none" : "";
  savePathwayField("onlyUnproto", state.settings.onlyUnproto);
};
uClear.onclick = () => {
  unprotoData.innerHTML = "";
  state.unprotoCount = 0;
  uCount.textContent = "(0)";
  state.unprotoFrames.length = 0;
};
$("#left-clear").onclick = () => {
  if (state.settings.rawKissDisplay) { state.rawKissEntries = []; renderTab(state.activeTab); }
  else { state.tabs[state.activeTab].msgs = []; renderTab(state.activeTab); }
};
unprotoSend.onclick = () => sendUnproto();

export function saveUnprotoTo() {
  state.settings.unprotoTo = unprotoTo.value.trim().toUpperCase();
  savePathwayField("unprotoTo", state.settings.unprotoTo);
}
export function savePathwayField(field, val) {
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
export function saveUnprotoVia() {
  state.settings.unprotoVia = unprotoVia.value.trim().toUpperCase();
  savePathwayField("unprotoVia", state.settings.unprotoVia);
}
export function scheduleUnprotoToSave() { clearTimeout(state.unprotoToSaveTimer); state.unprotoToSaveTimer = setTimeout(saveUnprotoTo, 300); }
export function scheduleUnprotoViaSave() { clearTimeout(state.unprotoViaSaveTimer); state.unprotoViaSaveTimer = setTimeout(saveUnprotoVia, 300); }

// ── Reverse the Via path order (⇄ button at the end of the Via field) ──
// Flips the hop order of whatever is currently typed/loaded in the field so a
// return path can be reused on the way back without retyping it. The field's
// own separator style is preserved (commas stay commas, otherwise spaces).
export const unprotoViaRev = $("#unproto-via-rev");
export function viaPathParts(raw) {
  return String(raw || "").trim().split(/[\s,]+/).filter(Boolean);
}
export function syncViaRevState() {
  if (!unprotoViaRev) return;
  // Dim only — never hard-disable, so a stale flag can't swallow a real click.
  const idle = viaPathParts(unprotoVia.value).length < 2;
  unprotoViaRev.dataset.idle = idle ? "1" : "0";
  unprotoViaRev.setAttribute("aria-disabled", idle ? "true" : "false");
}
export function reverseViaPath() {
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
unprotoData.addEventListener("mousedown", (e) => {
  const span = e.target.closest ? e.target.closest(".h-via[data-via]") : null;
  state.viaClickDown = span ? { x: e.clientX, y: e.clientY } : null;
  // Snapshot the selection BEFORE the default mousedown action collapses it:
  // if the user had text selected, this click is a copy/dismiss gesture, not
  // a "load this path" request.
  const sel = window.getSelection();
  state.viaClickHadSelection = !!(sel && !sel.isCollapsed);
});
unprotoData.addEventListener("click", (e) => {
  const span = e.target.closest ? e.target.closest(".h-via[data-via]") : null;
  if (!span) return;
  // Don't hijack a drag-select — copying text out of the log must still work.
  const sel = window.getSelection();
  if (state.viaClickHadSelection || (sel && !sel.isCollapsed)) return;
  if (state.viaClickDown && (Math.abs(e.clientX - state.viaClickDown.x) > 4 || Math.abs(e.clientY - state.viaClickDown.y) > 4)) return;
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

export async function sendUnproto() {
  const to = unprotoTo.value.trim().toUpperCase();
  const msg = unprotoMsg.value.trim();
  const via = unprotoVia.value.trim();
  state.settings.unprotoTo = to;
  state.settings.unprotoVia = via.trim().toUpperCase();
  savePathwayField("unprotoTo", state.settings.unprotoTo);
  savePathwayField("unprotoVia", state.settings.unprotoVia);
  if (!to || !msg || !state.conn || !state.conn.cx) return;
  const parts = to.split("-");
  const base = parts[0];
  const ssid = (parts.length > 1 && parseInt(parts[1])) || 0;
  try {
    await invoke(connCmd("ax25_send_ui", "agw_send_ui"), { connId: state.conn.id, dest: base, destSsid: ssid, text: msg, via });
    if (window.resetHistoryNav) window.resetHistoryNav("unproto-msg");
    unprotoMsg.value = "";
    unprotoStatus.textContent = "";
  } catch (err) {
    unprotoStatus.textContent = "\u2715 " + err;
    unprotoStatus.style.color = "var(--red)";
  }
}
