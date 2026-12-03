// ── AX.25 Connected-Mode Session Management ───────────────
//
// Manages the state machine for AX.25 connected-mode sessions.
// Each KISS TCP connection can have up to MAX_TABS simultaneous sessions.
//
// Protocol timers (matching linpac/BPQ defaults unless overridden in Settings):
//   T1 — Retransmission timeout: how long to wait for an ACK before retrying
//   T2 — ACK delay (1s): batch multiple ACKs into a single RR (Receive Ready)
//   T3 — Inactivity probe (5min): send RR+P to check if remote is still alive
//
// NOTE: session timers are driven from the user's KISS Settings values
// (loaded via `KissTiming::from_settings_or_default`); the 3s/1s values below
// are the historical module defaults used only when settings are absent (and
// the AGW path still uses KissTiming::default). See settings.rs / commands.rs.
//
// Retry strategy:
//   - Each I-frame is tracked with N(S) sequence number
//   - If no ACK within T1, retransmit up to N2 times
//   - On N2 exhaustion, disconnect and report "Retry limit exceeded"

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;

use crate::ax25;
use crate::kiss;

// ── Submodules (split for readability) ─────────────────────
//
// The former single-file module, split by concern. Everything is re-exported
// here so `crate::session::X` (and `crate::kernel::session::X`) keep resolving
// for the rest of the crate and the integration tests.
mod engine;
mod routing;
mod state_machine;
#[cfg(test)]
mod tests;
mod timers;
mod types;

pub(crate) use engine::*;
pub use routing::*;
pub(crate) use state_machine::*;
pub use timers::*;
pub use types::*;

/// K2K AppState — the managed app state.
///
/// Re-exported from the `app` layer (Seam 2/4): the definition genuinely lives
/// in `app/state.rs` (`AppState` wraps a single `Mutex<AppCore>`), so `kernel/`
/// carries no state type of its own — this `pub use` simply lets the many
/// existing `crate::session::AppState` command signatures keep compiling while
/// the type is owned by the app layer.
pub use crate::app::state::AppState;

/// Emit a decoded AX.25 frame to the Unproto monitor panel.
///
/// Re-exported from `kernel::output` (the single home of the output seam), so
/// call sites can keep using `crate::session::emit_unproto_frame`.
pub use crate::kernel::output::{emit_tx_frame, emit_unproto_frame};
