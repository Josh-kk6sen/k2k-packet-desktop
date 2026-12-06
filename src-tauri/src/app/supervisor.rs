// ─ K2K Packet Desktop — auto-connect supervisor ────────────────────────────
//
// The TNC link used to be owned by whatever front-end was open: the browser
// dialled 500 ms after a page load (`loadSettings()` in src/app.js), and
// nothing dialled at all at process start. So a headless server that came up
// with nobody watching had no link — no beacons, no message board — even
// though settings said "connect on start".
//
// This supervisor is the backend's own answer to that: while
// `autoConnect` + a callsign + a target are configured, it keeps a live link
// in the process, with no window and no tab involved.
//
// Scope, deliberately:
//   * it dials when there is no connection for the configured target, and
//   * it re-dials when a link it can see has been marked down (the reader
//     task exited) — the entry is removed first so the transport closes
//     cleanly,
//   * it never probes or forces a link that still reports connected. Silent
//     RX stalls are a separate watchdog (not implemented yet).
//   * an explicit Disconnect sets `autoconnect_suppressed`, so a deliberate
//     teardown is not undone five seconds later.

use std::time::Duration;

use crate::app::Out;
use crate::kernel::output::KernelOutput;
use crate::session::{AppState, Protocol};
use crate::settings::{AppSettings, ProtocolPref};

/// Wait before the first attempt: on a Raspberry Pi the USB serial adapter
/// enumerates well after the service starts (measured: service 10:53:50,
/// `ttyUSB0` 10:54:42), so dialling instantly at boot would always fail.
const FIRST_DELAY: Duration = Duration::from_secs(2);
/// Re-check cadence. Also the retry cadence after a failed dial.
const POLL: Duration = Duration::from_secs(5);

/// Where the configured link lives.
#[derive(Clone, PartialEq)]
enum Target {
    Tcp {
        host: String,
        port: u16,
        protocol: Protocol,
    },
    Serial {
        device: String,
        baud: u32,
        /// SERIAL (Kantronics KISS) or OPEN_TNC — both are serial transports and
        /// are distinguished only by the protocol the connection carries.
        protocol: Protocol,
    },
}

impl Target {
    fn describe(&self) -> String {
        match self {
            Target::Tcp { host, port, .. } => format!("{host}:{port}"),
            Target::Serial { device, baud, .. } => format!("{device} @ {baud}"),
        }
    }

    /// True when this connection entry is the link the target names.
    fn matches(&self, c: &crate::kernel::session::TcpClient) -> bool {
        match self {
            Target::Tcp {
                host,
                port,
                protocol,
            } => c.protocol == *protocol && c.info.host == *host && c.info.port == *port,
            Target::Serial {
                device, protocol, ..
            } => c.protocol == *protocol && c.info.host == *device,
        }
    }
}

/// Start the supervisor as a background task on the current runtime.
pub fn spawn(state: AppState, out: Out) {
    tokio::spawn(async move {
        let mut last_error: Option<String> = None;
        tokio::time::sleep(FIRST_DELAY).await;
        loop {
            match tick(&state, &out, &mut last_error).await {
                Ok(()) => {}
                Err(e) => {
                    // Log a failing attempt once, not every five seconds.
                    if last_error.as_deref() != Some(e.as_str()) {
                        out.log_line(&format!("Auto-connect: {e}"));
                        last_error = Some(e);
                    }
                }
            }
            tokio::time::sleep(POLL).await;
        }
    });
}

async fn tick(state: &AppState, out: &Out, last_error: &mut Option<String>) -> Result<(), String> {
    let Some(settings) = out.load_settings()? else {
        return Ok(()); // no settings file yet — nothing configured
    };
    let Some((target, base, ssid)) = resolve(&settings) else {
        return Ok(());
    };

    // Anything to do? Look at the live connection list.
    let mut stale_id: Option<String> = None;
    let mut already_up = false;
    {
        let core = state.core.lock().await;
        if core.autoconnect_suppressed {
            return Ok(());
        }
        for arc in &core.connections {
            let Ok(c) = arc.try_lock() else { continue };
            if !target.matches(&c) {
                continue;
            }
            if c.info.connected {
                already_up = true;
            } else {
                stale_id = Some(c.info.id.clone());
            }
        }
    }
    if already_up {
        return Ok(());
    }

    // A dead entry for our own target: remove it (aborts its tasks, closes the
    // transport) so the transport does not stay half-open underneath the
    // re-dial.
    if let Some(id) = stale_id {
        state.core.lock().await.remove_connection_by_id(&id).await;
        out.log_line(&format!(
            "Auto-connect: re-dialling {} (previous link was down)",
            target.describe()
        ));
    }

    let id = format!(
        "c-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let (host, port, protocol) = match &target {
        Target::Tcp {
            host,
            port,
            protocol,
        } => (host.clone(), *port, *protocol),
        Target::Serial {
            device,
            baud,
            protocol,
        } => (device.clone(), *baud as u16, *protocol),
    };

    crate::commands::connect_to_server_impl(
        state,
        out.clone(),
        id,
        base.clone(),
        host,
        port,
        base,
        ssid,
        protocol,
    )
    .await?;

    out.log_line(&format!(
        "Auto-connect: connected to {} as {}{}",
        target.describe(),
        target_callsign(&settings),
        if ssid > 0 {
            format!("-{ssid}")
        } else {
            String::new()
        }
    ));
    *last_error = None;
    Ok(())
}

fn target_callsign(s: &AppSettings) -> String {
    s.callsign
        .split('-')
        .next()
        .unwrap_or("")
        .trim()
        .to_uppercase()
}

/// Settings → (target, callsign base, ssid). `None` = not configured enough to
/// dial, which is a normal state on a fresh install and must not log noise.
fn resolve(s: &AppSettings) -> Option<(Target, String, u8)> {
    if !s.auto_connect {
        return None;
    }
    let callsign = s.callsign.trim();
    if callsign.is_empty() {
        return None;
    }
    let (base, ssid) = split_callsign(callsign);
    if base.is_empty() {
        return None;
    }
    let target = match s.protocol {
        ProtocolPref::KissSerial => {
            let device = s.serial_port.trim();
            if device.is_empty() {
                return None;
            }
            Target::Serial {
                device: device.to_string(),
                baud: if s.baud == 0 { 9600 } else { s.baud },
                protocol: Protocol::SERIAL,
            }
        }
        // OpenTNC over serial: same serial shape, its own protocol so the
        // connect path runs the OpenTNC setup (AGWPE/KISS chosen by openTncMode).
        ProtocolPref::OpenTnc => {
            let device = s.serial_port.trim();
            if device.is_empty() {
                return None;
            }
            Target::Serial {
                device: device.to_string(),
                baud: if s.baud == 0 { 9600 } else { s.baud },
                protocol: Protocol::OPEN_TNC,
            }
        }
        ProtocolPref::Agwpe => {
            let host = s.host.trim();
            if host.is_empty() {
                return None;
            }
            Target::Tcp {
                host: host.to_string(),
                port: if s.port == 0 { 8000 } else { s.port },
                protocol: Protocol::AGW,
            }
        }
        ProtocolPref::Kiss => {
            let host = s.host.trim();
            if host.is_empty() {
                return None;
            }
            Target::Tcp {
                host: host.to_string(),
                port: if s.port == 0 { 8001 } else { s.port },
                protocol: Protocol::KISS,
            }
        }
    };
    Some((target, base, ssid))
}

/// `KK6SEN-7` → (`KK6SEN`, 7). Matches the front-end's split exactly.
fn split_callsign(callsign: &str) -> (String, u8) {
    let mut parts = callsign.split('-');
    let base = parts.next().unwrap_or("").trim().to_uppercase();
    let ssid = parts
        .next()
        .and_then(|p| p.trim().parse::<u8>().ok())
        .unwrap_or(0);
    (base, ssid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(protocol: ProtocolPref) -> AppSettings {
        AppSettings {
            protocol,
            callsign: "kk6sen-7".into(),
            host: " 192.168.1.145 ".into(),
            port: 0,
            serial_port: "/dev/ttyUSB0".into(),
            baud: 0,
            auto_connect: true,
            ..AppSettings::default()
        }
    }

    #[test]
    fn split_callsign_uppercases_and_reads_ssid() {
        assert_eq!(split_callsign("kk6sen-7"), ("KK6SEN".to_string(), 7));
        assert_eq!(split_callsign("KK6SEN"), ("KK6SEN".to_string(), 0));
        assert_eq!(split_callsign(" KK6SEN-15 "), ("KK6SEN".to_string(), 15));
    }

    #[test]
    fn serial_target_uses_device_and_default_baud() {
        let (t, base, ssid) = resolve(&settings(ProtocolPref::KissSerial)).unwrap();
        assert_eq!(base, "KK6SEN");
        assert_eq!(ssid, 7);
        match t {
            Target::Serial {
                device,
                baud,
                protocol,
            } => {
                assert_eq!(device, "/dev/ttyUSB0");
                assert_eq!(baud, 9600);
                assert_eq!(protocol, Protocol::SERIAL);
            }
            _ => panic!("expected serial target"),
        }
    }

    #[test]
    fn tcp_targets_trim_host_and_default_ports() {
        let (t, _, _) = resolve(&settings(ProtocolPref::Agwpe)).unwrap();
        match t {
            Target::Tcp {
                host,
                port,
                protocol,
            } => {
                assert_eq!(host, "192.168.1.145");
                assert_eq!(port, 8000);
                assert_eq!(protocol, Protocol::AGW);
            }
            _ => panic!("expected tcp target"),
        }
        let (t, _, _) = resolve(&settings(ProtocolPref::Kiss)).unwrap();
        match t {
            Target::Tcp { port, protocol, .. } => {
                assert_eq!(port, 8001);
                assert_eq!(protocol, Protocol::KISS);
            }
            _ => panic!("expected tcp target"),
        }
    }

    #[test]
    fn unconfigured_settings_resolve_to_none() {
        let mut s = settings(ProtocolPref::KissSerial);
        s.auto_connect = false;
        assert!(resolve(&s).is_none());
        let mut s = settings(ProtocolPref::Kiss);
        s.callsign = "  ".into();
        assert!(resolve(&s).is_none());
        let mut s = settings(ProtocolPref::Kiss);
        s.host = "".into();
        assert!(resolve(&s).is_none());
        let mut s = settings(ProtocolPref::KissSerial);
        s.serial_port = "".into();
        assert!(resolve(&s).is_none());
    }
}
