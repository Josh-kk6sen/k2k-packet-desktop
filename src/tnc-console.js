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
