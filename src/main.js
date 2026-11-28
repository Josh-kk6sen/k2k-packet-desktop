// K2K Packet Desktop — Framework 3 frontend entry point.
//
// Move-in progress, surface by surface, behavior-preserving. The six inline
// <script> blocks that used to live in index.html are now ES modules under
// src/, imported here in the same relative order. Each module was migrated
// verbatim and keeps any identifier the HTML or generated strings reference
// on window (classic-script globals would otherwise vanish under modules).
//
// This module tree is the single frontend entry point: index.html loads only
// this file (see the <script type="module" src="/src/main.js"> tag). The old
// opaque shipped bundle (public/assets/index-DkQAlvay.js) is no longer
// loaded — it exists only in git history from before the Framework 3 port.
//
// CSS NOTE: the live stylesheet is src/styles/main.css, linked from
// index.html. There is no inline <style> block any more.

// Transport first: it installs the browser IPC shim the legacy modules use.
import "./transport";
import "./logging";
import "./pbbs";
import "./tnc-console";
import "./protocol";
import "./history";
import "./beacon";
import "./font-colors";
import "./app";

console.debug("[k2k] Framework 3 entry loaded");