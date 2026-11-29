// K2K Packet Desktop — Protocol dropdown + port/KISS-settings defaults.
// Migrated verbatim from index.html inline <script> blocks (Phase A).
// `applyProtocolDefaults` stays on window (called from inline onchange /
// init in index.html).

import { invoke } from "./transport.js";

// Custom protocol dropdown (the styled popup, not a native <select>).
(function (d) {
  var rescan = d.getElementById("refresh-serial-ports");
  if (rescan) {
    rescan.addEventListener("click", function (e) {
      e.preventDefault();
      window.populateSerialPorts().then(function () { spOpen(); });
    });
  }
  var sel = d.getElementById("cs-protocol-selected");
  var opts = d.getElementById("cs-protocol-options");
  var hidden = d.getElementById("set-protocol");
  if (!sel || !opts || !hidden) return;
  sel.addEventListener("click", function (e) {
    opts.classList.toggle("open");
    sel.classList.toggle("open");
    e.stopPropagation();
  });
  opts.querySelectorAll(".cs-opt").forEach(function (opt) {
    opt.addEventListener("click", function () {
      hidden.value = this.getAttribute("data-value");
      sel.querySelector(".cs-text").innerHTML = this.innerHTML;
      opts.classList.remove("open");
      sel.classList.remove("open");
      hidden.dispatchEvent(new Event("change", { bubbles: true }));
    });
  });
  d.addEventListener("click", function () {
    opts.classList.remove("open");
    sel.classList.remove("open");
  });
})(document);

// Fill the serial-port dropdown from the backend.
//
// This was a `<datalist>` on the text field; WebView2 renders that as a small
// autofill bubble holding bare port names, so the Windows list read "COM4" with
// nothing else and did not look like a dropdown at all. The field is now a
// combobox: click it and you get the same styled popup as the protocol select,
// each row showing the port plus its description underneath in grey — and you
// can still type a path by hand (a USB adapter that is not enumerated right now
// stays usable, which a plain <select> would break).
function serialPortSecondary(p) {
  const desc = (p.description || "").trim();
  if (desc) return desc;
  // Windows: give the raw device name the way Linux shows the /dev path.
  if (/^COM\d+$/i.test(p.port)) return "\\\\.\\" + p.port;
  return "no description reported";
}

function spOptions() {
  return document.getElementById("serial-port-options");
}

function spOpen() {
  const box = spOptions();
  if (!box) return;
  box.classList.add("open");
}

function spClose() {
  const box = spOptions();
  if (box) box.classList.remove("open");
}

function pickSerialPort(value) {
  const input = document.getElementById("set-serial-port");
  if (!input) return;
  input.value = value;
  // Other modules listen for these (settings merge-save, console target); a
  // programmatic .value assignment fires neither.
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.dispatchEvent(new Event("change", { bubbles: true }));
  // Focus before closing: the field reopens the list on focus, so closing first
  // left the popup sitting open after a pick.
  input.focus();
  spClose();
}

// Typing filters the port list instead of being blocked: every row whose port or
// description contains what is typed stays visible.
function spFilter() {
  const input = document.getElementById("set-serial-port");
  const box = spOptions();
  if (!input || !box) return;
  const q = input.value.trim().toLowerCase();
  let shown = 0;
  box.querySelectorAll(".sp-opt[data-value]").forEach(function (row) {
    const hay = (row.getAttribute("data-value") + " " + (row.getAttribute("data-desc") || "")).toLowerCase();
    const hit = !q || hay.indexOf(q) !== -1;
    row.style.display = hit ? "" : "none";
    if (hit) shown++;
  });
  if (shown) spOpen();
}

window.populateSerialPorts = async function () {
  var box = spOptions();
  if (!box) return;
  var ports = [];
  try {
    ports = (await invoke("list_serial_ports")) || [];
  } catch (e) {
    ports = [];
  }
  var current = ((document.getElementById("set-serial-port") || {}).value || "").toLowerCase();
  box.innerHTML = "";
  if (!ports.length) {
    var empty = document.createElement("div");
    empty.className = "cs-opt sp-opt sp-empty";
    empty.textContent = "No serial ports found — type the device path";
    box.appendChild(empty);
    return;
  }
  ports.forEach(function (p) {
    var row = document.createElement("div");
    row.className = "cs-opt sp-opt";
    row.setAttribute("data-value", p.port);
    row.setAttribute("data-desc", p.description || "");
    var name = document.createElement("span");
    name.className = "sp-opt-name";
    name.textContent = p.port;
    var desc = document.createElement("span");
    desc.className = "sp-opt-desc";
    desc.textContent = serialPortSecondary(p);
    row.appendChild(name);
    row.appendChild(desc);
    row.title = p.port + (serialPortSecondary(p) ? " — " + serialPortSecondary(p) : "");
    if (String(p.port).toLowerCase() === current) row.style.background = "var(--hover)";
    row.addEventListener("click", function () {
      pickSerialPort(this.getAttribute("data-value"));
    });
    box.appendChild(row);
  });
};

// Combobox wiring, once.
(function (d) {
  var input = d.getElementById("set-serial-port");
  var box = spOptions();
  if (!input || !box) return;
  input.addEventListener("click", function (e) {
    spOpen();
    e.stopPropagation();
  });
  input.addEventListener("focus", spOpen);
  input.addEventListener("input", spFilter);
  input.addEventListener("keydown", function (e) {
    if (e.key === "Escape") { spClose(); }
    if (e.key === "Enter") {
      // Enter takes the only remaining match, otherwise it just closes so the
      // Settings form is never submitted by a stray keypress.
      var rows = Array.prototype.filter.call(
        box.querySelectorAll(".sp-opt[data-value]"),
        function (r) { return r.style.display !== "none"; }
      );
      if (box.classList.contains("open") && rows.length === 1) {
        e.preventDefault();
        pickSerialPort(rows[0].getAttribute("data-value"));
      } else {
        spClose();
      }
    }
  });
  d.addEventListener("click", function (e) {
    if (!e.target.closest || !e.target.closest("#serial-port-wrap")) spClose();
  });
})(document);

// Apply the port + KISS-settings visibility defaults for the chosen protocol
// (AGWPE → 8000/hidden, KISS → 8001/visible, KISS-SERIAL → serial group).
// `resetPortDefaults` is true when the user just picked a protocol (so the port
// number can follow it), false when we are only syncing visibility — otherwise
// merely opening Settings would overwrite a custom port with 8000/8001.
window.applyProtocolDefaults = function (resetPortDefaults) {
  var sel = document.getElementById("set-protocol");
  var port = document.getElementById("set-port");
  var kg = document.getElementById("kiss-settings-group");
  var sg = document.getElementById("serial-settings-group");
  var tcp = document.getElementById("tcp-settings-group");
  var tcpTitle = document.getElementById("tcp-settings-title");
  var portHint = document.getElementById("tcp-port-hint");
  if (!sel) return;
  var serial = sel.value === "KISS-SERIAL";
  // One shape for every protocol: Connection holds only Protocol + Auto-Connect,
  // then a transport group underneath. Only the transport group swaps.
  if (kg) kg.style.display = sel.value === "AGWPE" ? "none" : "";
  if (sg) sg.style.display = serial ? "" : "none";
  if (tcp) tcp.style.display = serial ? "none" : "";
  if (tcpTitle && !serial) {
    tcpTitle.textContent = sel.value === "AGWPE" ? "TCP AGWPE (Direwolf)" : "TCP KISS (Direwolf)";
  }
  if (portHint && !serial) {
    portHint.textContent = sel.value === "AGWPE" ? "AGWPE port (Direwolf default 8000)" : "KISS TCP port (Direwolf default 8001)";
  }
  // Never touch the TCP endpoint while serial is selected — switching transports
  // must not clobber the other transport's saved endpoint.
  if (!serial && resetPortDefaults !== false) {
    var saved = (window.k2kSavedEndpoint && window.k2kSavedEndpoint()) || {};
    var defPort = sel.value === "AGWPE" ? "8000" : "8001";
    var sameProto = saved.protocol === sel.value;
    // A saved endpoint for THIS protocol wins; otherwise fall back to the
    // transport default (AGWPE 8000, KISS TCP 8001).
    if (port) {
      port.value = sameProto && saved.port ? String(saved.port) : defPort;
      port.placeholder = defPort;
    }
    var hostInput = document.getElementById("set-host");
    if (hostInput) {
      // Coming back from a serial TNC, the saved host may still be a device path
      // left by the old bug; never show that as an IP.
      var savedHost = String(saved.host || "").trim();
      var looksLikeDevice = /^\/dev\//i.test(savedHost) || /^COM\d+$/i.test(savedHost);
      if (looksLikeDevice) savedHost = "";
      if (sameProto && savedHost) {
        hostInput.value = savedHost;
      } else if (!hostInput.value || looksLikeDevice || /^\/dev\//i.test(hostInput.value) || /^COM\d+$/i.test(hostInput.value)) {
        hostInput.value = hostInput.placeholder || "127.0.0.1";
      }
    }
  }
  // The TNC command console only exists for a serial TNC — no other transport
  // has a command channel.
  var tc = document.getElementById("tnc-console-btn");
  if (tc) tc.style.display = serial ? "" : "none";
  if (serial) window.populateSerialPorts();
};