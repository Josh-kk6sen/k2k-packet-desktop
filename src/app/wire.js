// K2K Packet Desktop — DOM wiring.
//
// Every control that used to carry an inline on* attribute in index.html is
// bound here, by element id, to the module function it calls. One place binds
// HTML to code, so no attribute reaches a global and no window.* alias is
// needed. Imported by app.js after the modules that own the handlers.
import { openBeaconConfirm } from "../beacon.js";
import { openFontColors, fcCancel, fcSave, fcDefaults } from "../font-colors.js";
import { showSuggestions, hideSuggestions } from "../history.js";
import { openLogDir } from "../logging.js";
import { openPbbsAdmin } from "../pbbs.js";
import { applyProtocolDefaults } from "../protocol.js";

function byId(id) { return document.getElementById(id); }
function on(id, ev, fn, opts) { const el = byId(id); if (el) el.addEventListener(ev, fn, opts); }

// ── toolbar indicators / buttons (were inline onclick) ──
on("beacon-indicator", "click", () => openBeaconConfirm());
on("pbbs-indicator", "click", () => openPbbsAdmin());
on("log-btn", "click", () => openLogDir());
on("open-fontcolors", "click", () => openFontColors());

// ── Font Colors dialog buttons ──
on("fc-close", "click", fcCancel);
on("fc-cancel", "click", fcCancel);
on("fc-defaults", "click", fcDefaults);
on("fc-save", "click", fcSave);

// ── warning dialogs (were inline onclick="…classList.remove('open')") ──
on("beacon-warning-ok", "click", () => byId("beacon-warning").classList.remove("open"));
on("mb-warning-ok", "click", () => byId("mb-warning").classList.remove("open"));

// ── uppercasing inputs (were inline oninput="this.value=…toUpperCase()") ──
for (const id of ["set-call", "set-ignored-dest", "set-beacon-dest", "set-beacon-via",
                  "set-mb-callsign", "set-mb-sysops", "set-mb-aliases"]) {
  on(id, "input", (e) => { e.target.value = e.target.value.toUpperCase(); });
}

// ── address inputs: uppercase + history suggestions ──
for (const id of ["via-input", "unproto-to", "unproto-via"]) {
  on(id, "input", (e) => { e.target.value = e.target.value.toUpperCase(); showSuggestions(id); });
  on(id, "focus", () => showSuggestions(id));
  on(id, "blur", () => hideSuggestions(id));
}

// ── offset font-size fields: clamp to -5..+5 on blur (were inline onblur) ──
for (const id of ["set-conn-fontsize", "set-unproto-fontsize"]) {
  on(id, "blur", (e) => {
    const v = parseInt(e.target.value, 10);
    if (v < -5 || v > 5) e.target.value = v < -5 ? -2 : 5;
  });
}

// ── theme select applies immediately (was inline onchange) ──
on("set-theme", "change", (e) => {
  document.documentElement.setAttribute("data-theme", e.target.value === "dark" ? "" : e.target.value);
});

// ── privacy checkbox shows/hides the aliases row (was inline onchange) ──
on("set-mb-privacy", "change", (e) => {
  const row = byId("mb-aliases-row");
  if (row) row.style.display = e.target.checked ? "" : "none";
});

// ── protocol select drives the per-protocol defaults ──
on("set-protocol", "change", () => applyProtocolDefaults());
// The OpenTNC mode selector changes which groups apply (AGWPE mode has no KISS
// parameters), so re-run the same visibility pass.
on("set-open-tnc-mode", "change", () => applyProtocolDefaults(false));

// ── the Settings form must not navigate on Enter ──
on("settings-form", "submit", (e) => e.preventDefault());
