// K2K Packet Desktop — module-level behaviour test for the split app/ modules.
//
// smoke_test.mjs proves the module tree LOADS and its controls are wired. This
// test proves the split modules still DO their job: it drives the real
// exported functions against a jsdom DOM and asserts what appears on screen.
// It is the regression gate for the app.js → app/*.js split (render, unproto,
// settings, core state), because a mechanical split can load cleanly and still
// render the wrong thing.
//
// Run: node tests/frontend/app_modules.mjs   (exit 0 = pass)
import { createRequire } from "module";
const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom");
import fs from "fs";
import path from "path";
import { pathToFileURL } from "url";
import { fileURLToPath } from "url";

const __dir = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dir, "../..");
const SRC = path.join(ROOT, "src");
const html = fs.readFileSync(path.join(ROOT, "index.html"), "utf8");

const failures = [];
const dom = new JSDOM(html, { url: "http://localhost/", runScripts: "dangerously", pretendToBeVisual: true });
const w = dom.window;

w.__TAURI_INTERNALS__ = {
  transformCallback: (cb) => cb,
  metadata: { currentWindow: { label: "main" } },
  invoke: () => Promise.resolve(null),
};
w.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };

const nodeSetTimeout = global.setTimeout;
global.window = w;
global.document = w.document;
global.getComputedStyle = w.getComputedStyle.bind(w);
global.MutationObserver = w.MutationObserver;
global.requestAnimationFrame = (cb) => nodeSetTimeout(cb, 16);
global.Event = w.Event;
global.CustomEvent = w.CustomEvent;
global.setInterval = () => 1;
global.clearInterval = () => {};
global.setTimeout = (cb, ms) => nodeSetTimeout(cb, ms || 0);
global.clearTimeout = (id) => nodeSetTimeout(() => {}, 0);

const core = await import(pathToFileURL(path.join(SRC, "app/core.js")).href);
const render = await import(pathToFileURL(path.join(SRC, "app/render.js")).href);
const unproto = await import(pathToFileURL(path.join(SRC, "app/unproto.js")).href);

const state = core.state;

// ── 1. shared state is one object every module sees ──
state.settings = { ...core.DEFAULT_SETTINGS, theme: "dark", deduplicatePackets: false, simpleUnproto: false };
if (state.settings.theme !== "dark") failures.push("state.settings not writable");

// ── 2. status dot ──
core.setConnStatus("connected", "Connected");
const dot = document.getElementById("conn-status");
if (dot.className !== "connected") failures.push(`setConnStatus class = ${dot.className}`);
if (!dot.innerHTML.includes("dot green")) failures.push("setConnStatus dot colour missing");

// ── 3. session transcript renders into the left panel ──
render.tabMsg(0, "sys", "hello from the split");
const left = document.getElementById("left-msgs");
if (!left.textContent.includes("hello from the split")) failures.push("tabMsg did not render into #left-msgs");
if (state.tabs[0].msgs.length !== 1) failures.push(`tab 0 msgs = ${state.tabs[0].msgs.length}`);

// ── 4. tab bar reflects the tab state ──
state.tabs[0].state = "connected";
state.tabs[0].remote = "KK6SEN-7";
render.refreshTabBar();
const label = document.querySelectorAll(".mode-tab")[0].querySelector(".remote-label");
if (!label.textContent.includes("KK6SEN-7")) failures.push(`tab label = "${label.textContent}"`);

// ── 5. unproto ingest + header rendering ──
unproto.ingestUnproto("KK6SEN", "BEACON", "test payload", "12:34:56", "UI-", "radio: fm KK6SEN to BEACON via KBETH,KELSO ctl UI pid F0", null, false);
// Rendering is coalesced to one pass per animation frame (a burst of frames
// must not rebuild the pane once per frame), so give the scheduler its frame.
await new Promise((r) => nodeSetTimeout(r, 40));
const entries = document.querySelectorAll("#unproto-data .u-entry");
if (entries.length !== 1) failures.push(`unproto entries = ${entries.length}`);
const hdr = document.querySelector("#unproto-data .u-header");
if (!hdr || !hdr.textContent.includes("KK6SEN")) failures.push("unproto header missing source call");
if (!hdr.textContent.includes("BEACON")) failures.push("unproto header missing destination");
const via = document.querySelector("#unproto-data .h-via");
if (!via) failures.push("unproto via span missing");
else if (via.dataset.via !== "KBETH KELSO") failures.push(`via data = "${via.dataset.via}"`);
if (document.getElementById("u-count").textContent !== "(1)") failures.push(`u-count = ${document.getElementById("u-count").textContent}`);

// ── 6. ignored destinations are dropped when simpleUnproto is on ──
state.settings.simpleUnproto = true;
state.settings.unprotoIgnoredDestinations = "BEACON";
unproto.renderUnproto();
if (document.querySelectorAll("#unproto-data .u-entry").length !== 0) failures.push("ignored destination still rendered");
state.settings.simpleUnproto = false;
state.settings.unprotoIgnoredDestinations = "NODES BEACON ID";
unproto.renderUnproto();
if (document.querySelectorAll("#unproto-data .u-entry").length !== 1) failures.push("entry lost after re-render");

// ── 7. via path normalisation (comma form → space form) ──
if (unproto.normViaPath("KBETH,KELSO*,WIDE2") !== "KBETH KELSO WIDE2") failures.push("normViaPath wrong");

// ── 8. endpoint badge: protocol on top, endpoint under it ──
state.conn = { id: "c-1", host: "192.168.1.20", port: 8001, cx: true, proto: "KISS" };
state.settings.showEndpointBadge = true;
render.renderEndpointBadge();
const badge = document.getElementById("endpoint-badge");
if (badge.classList.contains("hidden")) failures.push("badge hidden while enabled");
if (!document.getElementById("endpoint-proto").textContent.includes("TCP KISS")) failures.push(`badge proto = ${document.getElementById("endpoint-proto").textContent}`);
if (!document.getElementById("endpoint-addr").textContent.includes("192.168.1.20:8001")) failures.push(`badge addr = ${document.getElementById("endpoint-addr").textContent}`);
state.settings.showEndpointBadge = false;
render.renderEndpointBadge();
if (!badge.classList.contains("hidden")) failures.push("badge not hidden when toggled off");
state.settings.showEndpointBadge = true;
state.conn = null;

// ── 9. a replayed event keeps its own timestamp ──
// The backend stamps each event frame with the wall-clock time it was emitted.
// A page reload replays that buffer, so the transcript must use the stamp, not
// the reload time — otherwise the whole session looks like it just happened.
state.tabs[0].msgs.length = 0;
render.tabMsg(0, "sys", "replayed line", "04:02:50");
const stamped = state.tabs[0].msgs[state.tabs[0].msgs.length - 1];
if (stamped.ts !== "04:02") failures.push(`tabMsg ignored the event stamp: ${stamped.ts}`);
render.tabMsg(0, "sys", "local line");
const local = state.tabs[0].msgs[state.tabs[0].msgs.length - 1];
if (!/^\d{2}:\d{2}$/.test(local.ts)) failures.push(`local tabMsg stamp = ${local.ts}`);

// ingestUnproto must honour the stamp it is handed, and keep the raw-KISS
// entry in step with it.
state.unprotoFrames.length = 0;
unproto.ingestUnproto("KK6SEN", "N0CALL", "hello", "04:02:50", "UI-", "", "", false);
if (state.unprotoFrames[0].ts !== "04:02:50") failures.push(`ingestUnproto stamp = ${state.unprotoFrames[0].ts}`);

// ── 10. raw-KISS display mode hides the normal panes ──
state.settings.rawKissDisplay = true;
render.renderTab(0);
if (document.getElementById("compose").style.display !== "none") failures.push("raw KISS did not hide compose");
state.settings.rawKissDisplay = false;
render.renderTab(0);

console.log("=== app module behaviour ===");
if (failures.length) {
  for (const f of failures) console.log("  FAIL:", f);
  process.exit(1);
}
console.log("  all checks passed");
process.exit(0);
