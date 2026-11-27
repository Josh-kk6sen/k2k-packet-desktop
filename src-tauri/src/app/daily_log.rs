// ─ K2K Packet Desktop — backend daily-log tap ──────────────────────────────
//
// The daily `unproto` and `connected` logs used to be written by the browser
// front-end (`src/logging.js`): it listened for kernel events and called
// `append_log` over IPC/HTTP. That made the paper trail depend on a window
// being open — close the tab (or run headless with nobody watching) and the
// files simply stopped, while the radio side kept working.
//
// This module moves that capture to the backend. It is called from `Out::emit`
// — the ONE seam every kernel event already passes through — so desktop and
// headless produce identical logs with no GUI involved, and exactly one writer
// (the double `TX` lines came from two page-side listener registrations).
//
// Line formats are the ones the front-end produced, so existing logs and
// habits stay valid. Timestamps use 24-hour `HH:MM:SS`, matching the backend
// `_raw.log` lines.

use serde_json::Value;

/// Log one kernel event to today's daily log, if it is a kind we capture.
pub fn record(event: &str, payload: &Value) {
    let ts = chrono::Local::now().format("%H:%M:%S");
    match event {
        "unproto-frame" => {
            let sent = payload
                .get("sent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let radio_header = str_field(payload, "radio_header");
            let source = str_field(payload, "source");
            let dest = str_field(payload, "dest");
            let frame_type = {
                let f = str_field(payload, "frame_type");
                if f.is_empty() {
                    "UI".to_string()
                } else {
                    f
                }
            };
            let info = str_field(payload, "info");

            let mut line = format!("[{ts}] ");
            if sent {
                line.push_str("TX ");
            }
            if !radio_header.is_empty() {
                line.push_str(&radio_header);
                line.push(' ');
            }
            line.push_str(&source);
            if !dest.is_empty() {
                line.push_str(" to ");
                line.push_str(&dest);
            }
            line.push(' ');
            line.push_str(&frame_type);
            if !info.is_empty() {
                line.push(' ');
                line.push_str(&info);
            }
            crate::append_log("unproto", &line);
        }
        // Connected-mode conversation: one line per event, same wording as the
        // page-side capture used.
        "session-iframe" => crate::append_log(
            "connected",
            &format!("[{ts}] RX: {}", str_field(payload, "text")),
        ),
        "session-sent" => crate::append_log(
            "connected",
            &format!("[{ts}] TX: {}", str_field(payload, "text")),
        ),
        "session-connecting" => crate::append_log(
            "connected",
            &format!("[{ts}] connecting to {}", str_field(payload, "remote")),
        ),
        "session-connected" => crate::append_log(
            "connected",
            &format!("[{ts}] Connected to {}", str_field(payload, "remote")),
        ),
        "session-disconnected" => crate::append_log(
            "connected",
            &format!("[{ts}] disconnected: {}", str_field(payload, "reason")),
        ),
        _ => {}
    }
}

fn str_field(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tap must ignore events it does not capture and never panic on a
    /// payload that is missing every field it wants (a kernel event added
    /// later, or a malformed one).
    #[test]
    fn record_tolerates_unrelated_and_empty_events() {
        record("tnc-connected", &serde_json::json!({ "id": "c-1" }));
        record("unproto-frame", &serde_json::json!({}));
        record("session-iframe", &serde_json::json!({}));
        record("session-disconnected", &serde_json::json!({ "tab": 0 }));
    }
}
