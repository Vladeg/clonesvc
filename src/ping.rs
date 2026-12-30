//! Host liveness via ICMP — the ClubFoundry `host-liveness` approach.
//!
//! Why ping and not the iSCSI session: TrueNAS SCST keeps a dead session open
//! until the NOP timeout (minutes), so a rebooting PC still looks "connected"
//! through the whole window in which a reboot-driven switch has to act. ICMP is
//! the only signal that answers "is the PC up right now" honestly. A PC is DOWN
//! only after `PING_FAIL_THRESHOLD` consecutive failed pings at the rapid
//! cadence; any reply means it is up.
//!
//! Fail-closed (ClubFoundry audit item): if the `ping` binary cannot even spawn
//! (missing/unprivileged), every host is treated as UP so we do not mass-trigger
//! SWITCHes for the whole club; likewise a PC with no recorded IP is not probed.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// Consecutive failed pings before a host counts as down (ClubFoundry default
/// ~500 ms of continuous packet loss on defaults).
pub const PING_FAIL_THRESHOLD: usize = 3;
/// Interval between the rapid probe pings, milliseconds.
pub const PING_RAPID_INTERVAL_MS: u64 = 200;
/// Per-ping reply timeout, milliseconds.
pub const PING_TIMEOUT_MS: u64 = 1000;

/// Injectable ping: `Ok(true)` = host replied (up), `Ok(false)` = no reply
/// (down), `Err(())` = could not spawn `ping` (binary missing / no privilege).
pub type PingFn = Arc<dyn Fn(&str) -> Result<bool, ()> + Send + Sync>;

/// The real system `ping`. `ping -W` takes whole seconds, so round the timeout up.
fn system_ping(ip: &str) -> Result<bool, ()> {
    let secs = (PING_TIMEOUT_MS.max(1) + 999) / 1000;
    Command::new("ping")
        .args(["-c", "1", "-W", &secs.to_string(), ip])
        .output()
        .map(|o| o.status.success())
        .map_err(|_| ())
}

fn default_ping() -> PingFn {
    Arc::new(system_ping)
}

/// ClubFoundry `probeHostDown`: ping `PING_FAIL_THRESHOLD` times at the rapid
/// cadence; down only if every probe fails. A single reply means up. If the ping
/// cannot spawn, fail closed (report "not down").
pub async fn probe_host_down_with(ip: &str, ping: PingFn) -> bool {
    for i in 0..PING_FAIL_THRESHOLD {
        let ip = ip.to_string();
        let ping = ping.clone();
        let res = tokio::task::spawn_blocking(move || ping(&ip)).await.unwrap_or(Err(()));
        match res {
            Ok(true) => return false, // replied -> up
            Ok(false) => {}           // no reply -> keep probing
            Err(_) => return false,   // ping binary broken -> fail closed
        }
        if i + 1 < PING_FAIL_THRESHOLD {
            tokio::time::sleep(Duration::from_millis(PING_RAPID_INTERVAL_MS)).await;
        }
    }
    true // every probe failed -> down
}

pub async fn probe_host_down(ip: &str) -> bool {
    probe_host_down_with(ip, default_ping()).await
}

/// Liveness of every PC via ICMP, evaluated concurrently. Returns the subset of
/// `pcs` that are UP. A PC with no recorded IP is not probed and is reported UP
/// (fail closed — we cannot ask, so we do not declare it down).
pub async fn online_pcs_with(pcs: &[String], ips: &std::collections::HashMap<String, String>, ping: PingFn) -> Vec<String> {
    let mut online: Vec<String> = Vec::new();
    let mut tasks = Vec::new();
    for pc in pcs {
        match ips.get(pc) {
            Some(ip) => {
                let ip = ip.clone();
                let pc_task = pc.clone();
                let pc_key = pc.clone();
                let ping = ping.clone();
                tasks.push((
                    pc_key,
                    tokio::spawn(async move { (pc_task, !probe_host_down_with(&ip, ping).await) }),
                ));
            }
            None => online.push(pc.clone()), // no IP -> fail closed (treat as up)
        }
    }
    for (_, handle) in tasks {
        if let Ok((pc, up)) = handle.await {
            if up {
                online.push(pc);
            }
        }
    }
    online
}

pub async fn online_pcs(pcs: &[String], ips: &std::collections::HashMap<String, String>) -> Vec<String> {
    online_pcs_with(pcs, ips, default_ping()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn down_only_after_all_probes_fail() {
        let ping: PingFn = Arc::new(|_| Ok::<bool, ()>(false));
        assert!(probe_host_down_with("10.0.0.9", ping).await);
    }

    #[tokio::test]
    async fn up_as_soon_as_any_reply() {
        let ping: PingFn = Arc::new(|_| Ok::<bool, ()>(true));
        assert!(!probe_host_down_with("10.0.0.9", ping).await);
    }

    #[tokio::test]
    async fn fail_closed_when_ping_binary_broken() {
        let ping: PingFn = Arc::new(|_| Err(()));
        // cannot ask -> do NOT declare down (avoids mass SWITCH on a broken ping).
        assert!(!probe_host_down_with("10.0.0.9", ping).await);
    }

    #[tokio::test]
    async fn transient_loss_then_reply_is_up() {
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let ping: PingFn = Arc::new(move |_| {
            if n2.fetch_add(1, Ordering::SeqCst) < 2 {
                Ok::<bool, ()>(false)
            } else {
                Ok(true)
            }
        });
        assert!(!probe_host_down_with("10.0.0.9", ping).await);
    }

    #[tokio::test]
    async fn online_pcs_splits_live_and_dead_and_fails_closed_without_ip() {
        let mut ips = HashMap::new();
        ips.insert("live".to_string(), "10.0.0.1".to_string());
        ips.insert("dead".to_string(), "10.0.0.2".to_string());
        // "noip" has no recorded IP -> fail closed (counted up, not probed).
        let ping: PingFn = Arc::new(|ip| {
            if ip == "10.0.0.2" {
                Ok::<bool, ()>(false)
            } else {
                Ok(true)
            }
        });
        let pcs = vec![
            "live".to_string(),
            "dead".to_string(),
            "noip".to_string(),
        ];
        let online = online_pcs_with(&pcs, &ips, ping).await;
        assert!(online.iter().any(|p| p == "live"));
        assert!(online.iter().any(|p| p == "noip"), "no-IP PC fails closed (up)");
        assert!(!online.iter().any(|p| p == "dead"));
    }
}