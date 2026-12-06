// K2K Packet Desktop — Protocol dropdown + port/KISS-settings defaults.
// `populateSerialPorts` is imported by app/settings.js; `applyProtocolDefaults`
// is wired to the protocol dropdown by app/wire.js.

import { invoke } from "./transport.js";
import { k2kSavedEndpoint } from "./app/connection.js";

// Custom protocol dropdown (the styled popup, not a native <select>).
(function (d) {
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

// Fill the Serial Port <select> from the backend.
//
// Deliberately a plain <select>, like Theme / Font Size / Baud Rate: one CSS
// rule, one shared SVG chevron, the browser's own popup — which is also what
// guarantees only one dropdown is open at a time. Hand-typing a port was
// dropped in exchange for two guarantees: Linux `/dev/serial/by-id/*` stable
// names come back from the scan, and a saved path the scan no longer sees is
// injected so the setting can never silently disappear.
var serialPortDescs = {};

function spCaption(port) {
  var cap = document.getElementById("serial-port-desc");
  var sel = document.getElementById("set-serial-port");
  if (!cap) return;
  var desc = port ? serialPortDescs[port] || "" : "";
  cap.textContent = desc;
  if (sel) sel.title = port ? port + (desc ? " \u2014 " + desc : "") : "";
}

function spAddOption(sel, value, label) {
  var o = document.createElement("option");
  o.value = value;
  o.textContent = label;
  sel.appendChild(o);
  return o;
}

export async function populateSerialPorts(keepValue) {
  var sel = document.getElementById("set-serial-port");
  if (!sel) return;
  var ports = [];
  try {
    ports = (await invoke("list_serial_ports")) || [];
  } catch (e) {
    ports = [];
  }
  // Preserve the selection across a rescan (the element is rebuilt, so its value
  // would otherwise be lost). Falls back to the value settings asked for, since
  // Settings populates its fields before the scan has answered.
  var current = keepValue !== undefined ? keepValue : (sel.value || sel.dataset.want || "");
  serialPortDescs = {};
  ports.forEach(function (p) {
    serialPortDescs[p.port] = String(p.description || "").trim();
  });
  sel.innerHTML = "";
  var known = ports.some(function (p) { return p.port === current; });
  if (current && !known) {
    // Unplugged adapter, or a path set by hand: keep showing it instead of
    // quietly switching the user's port to whatever is first in the list.
    serialPortDescs[current] = "saved \u2014 not detected right now";
    spAddOption(sel, current, current);
  }
  ports.forEach(function (p) { spAddOption(sel, p.port, p.port); });
  if (!sel.options.length) spAddOption(sel, "", "no serial ports found");
  if (current) sel.value = current;
  spCaption(sel.value);
};

(function (d) {
  var sel = d.getElementById("set-serial-port");
  if (!sel) return;
  sel.addEventListener("change", function () { spCaption(this.value); });
  var rescan = d.getElementById("refresh-serial-ports");
  if (rescan) {
    rescan.addEventListener("click", function (e) {
      e.preventDefault();
      populateSerialPorts();
    });
  }
})(document);

// Apply the port + KISS-settings visibility defaults for the chosen protocol
// (AGWPE → 8000/hidden, KISS → 8001/visible, KISS-SERIAL → serial group).
// `resetPortDefaults` is true when the user just picked a protocol (so the port
// number can follow it), false when we are only syncing visibility — otherwise
// merely opening Settings would overwrite a custom port with 8000/8001.
export function applyProtocolDefaults(resetPortDefaults) {
  var sel = document.getElementById("set-protocol");
  var port = document.getElementById("set-port");
  var kg = document.getElementById("kiss-settings-group");
  var sg = document.getElementById("serial-settings-group");
  var tcp = document.getElementById("tcp-settings-group");
  var tcpTitle = document.getElementById("tcp-settings-title");
  var portHint = document.getElementById("tcp-port-hint");
  if (!sel) return;
  var serial = sel.value === "KISS-SERIAL" || sel.value === "OPENTNC";
  var openTnc = sel.value === "OPENTNC";
  var openModeSel = document.getElementById("set-open-tnc-mode");
  var openAgw = openTnc && (!openModeSel || openModeSel.value === "AGWPE");
  // One shape for every protocol: Connection holds only Protocol + Auto-Connect,
  // then a transport group underneath. Only the transport group swaps.
  // KISS parameters apply to everything except AGWPE — including OpenTNC, but
  // only in its KISS mode (AGWPE mode has no KISS parameters).
  if (kg) kg.style.display = (sel.value === "AGWPE" || openAgw) ? "none" : "";
  if (sg) sg.style.display = serial ? "" : "none";
  if (tcp) tcp.style.display = serial ? "none" : "";
  // The OpenTNC mode selector lives under the serial group and only for
  // OpenTNC. The Kantronics "put TNC in KISS on connect" checkbox is not used by
  // OpenTNC: the app runs the setup itself and reverts it on disconnect.
  var omRow = document.getElementById("open-tnc-mode-row");
  if (omRow) omRow.style.display = openTnc ? "" : "none";
  var tiRow = document.getElementById("tnc-init-row");
  if (tiRow) tiRow.style.display = openTnc ? "none" : "";
  var sgTitle = document.getElementById("serial-settings-title");
  if (sgTitle) sgTitle.textContent = openTnc ? "OpenTNC (Serial)" : "Serial TNC";
  if (tcpTitle && !serial) {
    tcpTitle.textContent = sel.value === "AGWPE" ? "TCP AGWPE (Direwolf)" : "TCP KISS (Direwolf)";
  }
  if (portHint && !serial) {
    portHint.textContent = sel.value === "AGWPE" ? "AGWPE port (Direwolf default 8000)" : "KISS TCP port (Direwolf default 8001)";
  }
  // Never touch the TCP endpoint while serial is selected — switching transports
  // must not clobber the other transport's saved endpoint.
  if (!serial && resetPortDefaults !== false) {
    var saved = k2kSavedEndpoint();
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
  if (serial) populateSerialPorts();
};