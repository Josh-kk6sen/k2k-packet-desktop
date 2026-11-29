// K2K Packet Desktop — TNC command console (serial TNCs only).
//
// A TNC in KISS mode ignores ASCII, so this window is a mode of its own: it
// takes the serial port, leaves KISS with `C0 FF C0`, and puts the TNC at its
// `cmd:` prompt. Commands go out as text; the TNC's output arrives on its own
// (the `tnc-console-data` event), exactly as the unit sent it — no parsing,
// because DISP/HELP/MHEARD are multi-line and `*** CONNECTED` answers only when
// the far end does. Closing can send the TNC back to KISS so the next Connect
// is instant.
//
// The button lives in the top bar and only appears for KISS-SERIAL, because no
// other transport has a command channel.

import { invoke, listen } from "./transport.js";

let isOpen = false;
let opening = false;
let history = [];
let histPos = -1;

function el(id) {
  return document.getElementById(id);
}

function append(text, cls) {
  const out = el("tnc-output");
  if (!out) return;
  const div = document.createElement("div");
  if (cls) div.className = cls;
  div.textContent = text;
  out.appendChild(div);
  out.scrollTop = out.scrollHeight;
}

function setBusy(busy) {
  const btn = el("tnc-send");
  const input = el("tnc-input");
  if (btn) btn.disabled = busy;
  if (input) input.disabled = busy;
}

function currentTarget() {
  // The SAVED settings win; the Settings widgets are only trustworthy once that
  // modal has populated them. Before that, `#set-serial-port` is empty and
  // `<select id="set-baud">` reports its first option (1200) no matter what baud
  // is configured — which opened the port at the wrong speed and produced
  // pure garbage.
  const live = (window.k2kSerialTarget && window.k2kSerialTarget()) || {};
  const domDevice = ((el("set-serial-port") || {}).value || "").trim();
  const domBaud = parseInt((el("set-baud") || {}).value, 10) || 0;
  return {
    device: (live.device || domDevice || "").trim(),
    baud: Number(live.baud) || domBaud || 9600,
  };
}

// The backend owns the truth about whether a console session exists; the
// window's own flag can go stale (unplugged adapter, restarted service).
async function sessionAlive() {
  try {
    const dev = await invoke("tnc_console_status");
    return !!dev;
  } catch (e) {
    return false;
  }
}

function logSystem(text) {
  if (typeof window.k2kLogSystem === "function") window.k2kLogSystem(text);
}

// A live connection owns the serial port, so the console cannot just take it.
// Rather than failing with a port-busy error, ask: the user is one click from
// disconnecting (which leaves KISS) and getting the prompt they clicked for.
function confirmOpen(state) {
  return new Promise(function (resolve) {
    const box = el("tnc-confirm");
    const text = el("tnc-confirm-text");
    const yes = el("tnc-confirm-yes");
    const no = el("tnc-confirm-no");
    if (!box || !yes || !no) { resolve(true); return; }

    // Shown EVERY time, whether or not a session is live: KISS is a mode the
    // TNC stays in, so "not connected" does not mean "safe to open".
    let msg;
    if (state.connected && state.inKiss) {
      msg = "The TNC is connected and in KISS mode, so it cannot answer ASCII commands right now. "
          + "Opening the console ends this session and takes the TNC out of KISS.";
      yes.textContent = "Disconnect and open console";
    } else if (state.connected) {
      msg = "The TNC is connected, so the serial port is in use. Opening the console ends this session.";
      yes.textContent = "Disconnect and open console";
    } else {
      msg = "Opening the console takes the TNC out of KISS mode (if it is in KISS), and no packets are "
          + "sent or received while this window is open.";
      yes.textContent = "Open console";
    }
    if (text) text.textContent = msg;
    box.classList.add("show");
    no.focus();
    function done(answer) {
      box.classList.remove("show");
      yes.removeEventListener("click", onYes);
      no.removeEventListener("click", onNo);
      resolve(answer);
    }
    function onYes() { done(true); }
    function onNo() { done(false); }
    yes.addEventListener("click", onYes);
    no.addEventListener("click", onNo);
  });
}

// ── Window geometry: drag, resize, expand ─────────────────────────────
//
// The console is its own little window. The header drags it, the eight edge
// bands resize it, and the button beside the × expands it to the whole app page
// (viewport, not OS fullscreen — the app keeps its own chrome). The rectangle is
// saved in settings so a resized or expanded console comes back the same way.
const GEO_MIN_W = 480;
const GEO_MIN_H = 300;
const GEO_DEFAULT_W = 1040;
let geom = null; // {x, y, w, h, maximized} — null until the user moves/resizes
let geomSaveTimer = null;

function dialogEl() {
  return el("tnc-dialog");
}

function currentRect() {
  const d = dialogEl();
  if (!d) return { x: 0, y: 0, w: GEO_DEFAULT_W, h: 400 };
  const r = d.getBoundingClientRect();
  return { x: r.left, y: r.top, w: r.width, h: r.height };
}

// Never smaller than the minimums, never larger than the page, and always leave
// a header's worth of the window grabbable so it cannot be dragged out of reach.
function clampRect(r) {
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const w = Math.max(GEO_MIN_W, Math.min(Math.round(r.w), vw));
  const h = Math.max(GEO_MIN_H, Math.min(Math.round(r.h), vh));
  const x = Math.max(0, Math.min(Math.round(r.x), Math.max(0, vw - 140)));
  const y = Math.max(0, Math.min(Math.round(r.y), Math.max(0, vh - 44)));
  return { x: x, y: y, w: w, h: h };
}

function applyGeom() {
  const d = dialogEl();
  if (!d) return;
  const maxed = !!(geom && geom.maximized);
  d.classList.toggle("tnc-maxed", maxed);
  d.classList.toggle("tnc-fixed", !!geom && !maxed);
  const maxBtn = el("tnc-max-btn");
  const glyph = el("tnc-max-glyph");
  if (maxBtn) maxBtn.title = maxed ? "Restore previous size" : "Expand to fill the window";
  if (glyph) {
    // Outward corners = expand; inward corners = restore.
    glyph.setAttribute("d", maxed
      ? "M1 5h4V1M13 5H9V1M1 9h4v4M13 9H9v4"
      : "M5 1H1v4M9 1h4v4M5 13H1V9M9 13h4V9");
  }
  if (!geom || maxed) {
    // Maximized is pure CSS (fills the page); leave no stale inline box behind
    // so restoring falls back to the saved rectangle below.
    if (!geom) {
      d.style.left = d.style.top = d.style.width = d.style.height = "";
    }
    if (maxed) {
      d.style.left = d.style.top = d.style.width = d.style.height = "";
    }
    return;
  }
  const r = clampRect(geom);
  geom.x = r.x;
  geom.y = r.y;
  geom.w = r.w;
  geom.h = r.h;
  d.style.left = r.x + "px";
  d.style.top = r.y + "px";
  d.style.width = r.w + "px";
  d.style.height = r.h + "px";
}

function toggleExpand() {
  const d = dialogEl();
  if (!d) return;
  if (!geom) geom = { x: 0, y: 0, w: GEO_DEFAULT_W, h: 400, maximized: false };
  if (!d.classList.contains("tnc-maxed") && !d.classList.contains("tnc-fixed")) {
    // First expand: remember the rectangle it is actually occupying now.
    const r = currentRect();
    geom.x = r.x;
    geom.y = r.y;
    geom.w = r.w;
    geom.h = r.h;
  }
  geom.maximized = !geom.maximized;
  applyGeom();
  saveGeom();
  const out = el("tnc-output");
  if (out) out.scrollTop = out.scrollHeight;
  const input = el("tnc-input");
  if (input && isOpen) input.focus();
}

// One mouse-drag helper for both moving and resizing: window-level listeners so
// the pointer can leave the dialog mid-drag without dropping the grab.
function startMouseDrag(e, onMove, onEnd) {
  if (e.button !== 0) return false;
  e.preventDefault();
  const move = function (ev) { onMove(ev); };
  const up = function () {
    window.removeEventListener("mousemove", move);
    window.removeEventListener("mouseup", up);
    document.body.classList.remove("tnc-dragging");
    if (onEnd) onEnd();
  };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
  document.body.classList.add("tnc-dragging");
  return true;
}

function wireResize(d) {
  d.querySelectorAll(".tnc-rz").forEach(function (handle) {
    handle.addEventListener("mousedown", function (e) {
      const dir = handle.getAttribute("data-dir") || "";
      const start = currentRect();
      const fromX = e.clientX;
      const fromY = e.clientY;
      if (geom && geom.maximized) return;
      const began = startMouseDrag(e, function (ev) {
        const dx = ev.clientX - fromX;
        const dy = ev.clientY - fromY;
        let x = start.x;
        let y = start.y;
        let w = start.w;
        let h = start.h;
        if (dir.indexOf("e") !== -1) w = start.w + dx;
        if (dir.indexOf("s") !== -1) h = start.h + dy;
        if (dir.indexOf("w") !== -1) { w = start.w - dx; x = start.x + dx; }
        if (dir.indexOf("n") !== -1) { h = start.h - dy; y = start.y + dy; }
        // Clamp on the size, but keep the opposite edge pinned: pushing an edge
        // past the minimum must stop it, not slide the whole window.
        if (w < GEO_MIN_W) {
          if (dir.indexOf("w") !== -1) x = start.x + start.w - GEO_MIN_W;
          w = GEO_MIN_W;
        }
        if (h < GEO_MIN_H) {
          if (dir.indexOf("n") !== -1) y = start.y + start.h - GEO_MIN_H;
          h = GEO_MIN_H;
        }
        const r = clampRect({ x: x, y: y, w: w, h: h });
        geom = { x: r.x, y: r.y, w: r.w, h: r.h, maximized: false };
        applyGeom();
      }, saveGeom);
      if (began) {
        d.classList.add("tnc-fixed");
        d.classList.remove("tnc-maxed");
      }
    });
  });
}

function wireDrag(d) {
  const header = d.querySelector("h2");
  if (!header) return;
  header.addEventListener("mousedown", function (e) {
    if (e.target.closest("button")) return; // × and expand keep their own job
    if (geom && geom.maximized) return;
    const start = currentRect();
    const fromX = e.clientX;
    const fromY = e.clientY;
    d.classList.add("tnc-fixed");
    startMouseDrag(e, function (ev) {
      const r = clampRect({
        x: start.x + (ev.clientX - fromX),
        y: start.y + (ev.clientY - fromY),
        w: start.w,
        h: start.h,
      });
      geom = { x: r.x, y: r.y, w: r.w, h: r.h, maximized: false };
      applyGeom();
    }, saveGeom);
  });
  // Double-clicking the header is the usual window gesture for expand/restore.
  header.addEventListener("dblclick", function (e) {
    if (e.target.closest("button")) return;
    toggleExpand();
  });
}

// One settings write per gesture, not one per mousemove.
function saveGeom() {
  if (!geom) return;
  clearTimeout(geomSaveTimer);
  geomSaveTimer = setTimeout(async function () {
    const g = geom;
    if (!g) return;
    try {
      const saved = await invoke("load_settings");
      const base = (saved && typeof saved === "object" && Object.keys(saved).length) ? saved : {};
      base.tncConsoleGeom = {
        x: Math.round(g.x),
        y: Math.round(g.y),
        w: Math.round(g.w),
        h: Math.round(g.h),
        maximized: !!g.maximized,
      };
      await invoke("save_settings", { settings: base });
    } catch (e) {
      // Geometry is a convenience. Never break the console over it.
    }
  }, 250);
}

async function loadGeom() {
  geom = null;
  try {
    const s = await invoke("load_settings");
    const g = s && s.tncConsoleGeom;
    if (g && typeof g === "object") {
      const w = Number(g.w);
      const h = Number(g.h);
      if (w >= GEO_MIN_W && h >= GEO_MIN_H) {
        geom = {
          x: Number(g.x) || 0,
          y: Number(g.y) || 0,
          w: w,
          h: h,
          maximized: !!g.maximized,
        };
      }
    }
  } catch (e) {
    geom = null;
  }
  applyGeom();
}

async function doOpen() {
  const { device, baud } = currentTarget();
  const label = el("tnc-device-label");
  if (!device) {
    append("No serial port configured. Set one in Settings → Serial TNC.", "tnc-err");
    return;
  }
  if (label) label.textContent = device + " @ " + baud + " baud";
  // These notes go BEFORE the banner: the banner ends with the prompt, and the
  // next thing typed is appended to that line.
  append("Opening " + device + " at " + baud + " baud…", "tnc-dim");
  append("The TNC is NOT in KISS mode while this window is open.", "tnc-dim");
  setBusy(true);
  try {
    const text = await invoke("tnc_console_open", { device: device, baud: baud });
    isOpen = true;
    if (text) append(text.replace(/\r/g, ""));
  } catch (e) {
    append(String(e), "tnc-err");
    // "already open" means a session exists that this window did not create
    // (an earlier failed close, or another tab): adopt it rather than leaving
    // the pane dead.
    isOpen = await sessionAlive();
  } finally {
    setBusy(false);
    const input = el("tnc-input");
    if (input && isOpen) input.focus();
  }
}

// A terminal puts what you type on the prompt line, so do that: append the
// command to the trailing `cmd:` instead of printing a separate "> cmd" row.
function appendInline(text) {
  const out = el("tnc-output");
  if (!out) return;
  const last = out.lastElementChild;
  if (last && !last.className && /cmd:\s*$/.test(last.textContent)) {
    // White for what the user typed, green for everything the TNC said —
    // including the `cmd:` prompt it sits on.
    const span = document.createElement("span");
    span.className = "tnc-typed";
    span.textContent = text;
    last.appendChild(span);
    out.scrollTop = out.scrollHeight;
  } else {
    append(text);
  }
}

async function doSend() {
  const input = el("tnc-input");
  if (!input || !isOpen) return;
  const line = input.value.trim();
  input.value = "";
  // A terminal sends one CR on an empty line — that is how a node is asked for
  // its prompt. It used to be swallowed as "nothing typed".
  if (line) {
    history.push(line);
    histPos = history.length;
    appendInline(line);
  }
  try {
    await invoke("tnc_console_send", { line: line });
  } catch (e) {
    append(String(e), "tnc-err");
    // A send fails when the port went away (USB unplugged, service restart).
    // Ask the backend instead of leaving a window that looks live but is not.
    if (!(await sessionAlive())) {
      isOpen = false;
      append("Console session is closed — reopen the console.", "tnc-dim");
    }
  }
  input.focus();
}

// The TNC's command character (`COMMAND $03`). A text input cannot carry a
// control byte, so Ctrl-C is captured here and sent as one raw 0x03: it is how
// you get `cmd:` back while connected, and how you leave a node prompt.
async function doCtrlC() {
  if (!isOpen) return;
  try {
    await invoke("tnc_console_ctrl_c");
  } catch (e) {
    append(String(e), "tnc-err");
  }
}

// Streamed output: complete lines, as the TNC sent them. One div per line so
// the pane keeps its scrollback and stays selectable.
function appendStreamed(text) {
  const out = el("tnc-output");
  if (!out || !text) return;
  String(text).split("\n").forEach(function (line) {
    const div = document.createElement("div");
    div.textContent = line;
    out.appendChild(div);
  });
  out.scrollTop = out.scrollHeight;
}

async function doClosePort() {
  if (!isOpen) return;
  const back = el("tnc-enter-kiss");
  // Off by default: closing the console leaves the TNC at `cmd:`, so its PBBS,
  // KA-Node and beacons keep working over RF. Opting in is the exception.
  const enterKiss = !!(back && back.checked);
  setBusy(true);
  try {
    const msg = await invoke("tnc_console_close", { enterKiss: enterKiss });
    append(msg, "tnc-dim");
    logSystem(enterKiss
      ? "KISS mode ENABLED — the TNC console put the unit back into KISS"
      : "KISS mode left DISABLED — the TNC is at its command prompt");
    isOpen = false;
  } catch (e) {
    append(String(e), "tnc-err");
  } finally {
    setBusy(false);
  }
}

async function closeWindow() {
  if (isOpen) await doClosePort();
  const ov = el("tnc-overlay");
  if (ov) ov.classList.remove("open");
}

function wire() {
  const btn = el("tnc-console-btn");
  if (!btn) return;

  btn.addEventListener("click", async function (e) {
    e.preventDefault();
    if (opening) return;
    const ov = el("tnc-overlay");
    if (!ov) return;
    opening = true;
    try {
    // Restore where the user last left the window before it becomes visible, so
    // it opens at its saved size instead of jumping from the default.
    await loadGeom();
    ov.classList.add("open");
    const out = el("tnc-output");
    if (out) out.innerHTML = "";

    // Always confirm first: opening the console takes the TNC out of KISS, and
    // a TNC left in KISS is not "idle" even when the app has no session.
    const session = window.k2kSerialSession;
    const connected = !!(session && typeof session.isConnected === "function" && session.isConnected());
    const inKiss = connected && typeof session.inKiss === "function" ? session.inKiss() : false;
    if (!(await confirmOpen({ connected: connected, inKiss: inKiss }))) {
      ov.classList.remove("open");
      return;
    }
    if (connected) {
      append("Disconnecting the current session…", "tnc-dim");
      try {
        await session.disconnect();
      } catch (err) {
        append("Disconnect reported: " + err, "tnc-dim");
      }
      if (out) out.innerHTML = "";
    }

    await doOpen();
    } finally {
      opening = false;
    }
  });

  const sendBtn = el("tnc-send");
  if (sendBtn) sendBtn.addEventListener("click", doSend);

  // Window chrome: expand/restore button, header drag, edge resize bands.
  const d = dialogEl();
  if (d) {
    const maxBtn = el("tnc-max-btn");
    if (maxBtn) maxBtn.addEventListener("click", function (e) {
      e.preventDefault();
      toggleExpand();
    });
    wireDrag(d);
    wireResize(d);
  }
  window.addEventListener("resize", function () {
    // The page shrank: pull the window back inside it (maximized follows CSS).
    if (geom && !geom.maximized) applyGeom();
  });

  // Before Framework 3 this module read the reply out of the send call, so
  // anything asynchronous (a `C` banner, monitor text, a mailbox prompt) only
  // appeared on the next keystroke. The backend streams it now.
  listen("tnc-console-data", function (e) {
    const payload = (e && e.payload) || {};
    appendStreamed(payload.text);
  });

  // Esc closes the window (releasing the port, same as the X). While the
  // confirm popup is up, Esc means Cancel — never "yes".
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Escape") return;
    const ov = el("tnc-overlay");
    if (!ov || !ov.classList.contains("open")) return;
    const box = el("tnc-confirm");
    if (box && box.classList.contains("show")) {
      const no = el("tnc-confirm-no");
      if (no) no.click();
      return;
    }
    e.preventDefault();
    closeWindow();
  });

  const x = el("tnc-close-btn");
  if (x) x.addEventListener("click", closeWindow);

  const input = el("tnc-input");
  if (input) {
    input.addEventListener("keydown", function (e) {
      if (e.key === "Enter") {
        e.preventDefault();
        doSend();
      } else if (e.ctrlKey && (e.key === "c" || e.key === "C")) {
        e.preventDefault();
        doCtrlC();
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        if (!history.length) return;
        histPos = Math.max(0, histPos - 1);
        input.value = history[histPos] || "";
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        histPos = Math.min(history.length, histPos + 1);
        input.value = history[histPos] || "";
      }
    });
  }
}

if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", wire);
} else {
  wire();
}
