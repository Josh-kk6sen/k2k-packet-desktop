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
      window.populateSerialPorts();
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

// Fill the serial-port suggestions from the backend. The field is a free-text
// input with a datalist, so a device that is not enumerated right now (USB
// adapters get re-numbered) can still be typed by hand and stays put.
window.populateSerialPorts = async function () {
  var list = document.getElementById("serial-port-list");
  if (!list) return;
  var ports = [];
  try {
    ports = (await invoke("list_serial_ports")) || [];
  } catch (e) {
    ports = [];
  }
  list.innerHTML = "";
  ports.forEach(function (p) {
    var o = document.createElement("option");
    o.value = p.port;
    if (p.description) o.label = p.description;
    list.appendChild(o);
  });
};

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