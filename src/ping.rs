//! Host liveness via ICMP — the ClubFoundry `host-liveness` approach.
//!
//! Why ping and not the iSCSI session: TrueNAS SCST keeps a dead session open
//! until the NOP timeout (minutes), so a rebooting PC still looks "connected"
//! through the whole window in which a reboot-driven switch has to act. ICMP is
//! the only signal that answers "is the PC up right now" honestly.
//!
//! ClubFoundry cadence (decoded from the app config): a continuous ADAPTIVE ping
//! loop over the PCs awaiting a switch. Normal cadence 3000 ms; the moment a PC
//! shows its first failed ping it enters rapid mode and the whole loop drops to
//! 100 ms; after `PING_FAIL_THRESHOLD` (5) consecutive failures — ~500 ms of
//! continuous packet loss — the PC is confirmed offline and the switch fires.
//! Any reply resets the PC to normal.
//!
//! Fail-closed (ClubFoundry audit item): if the `ping` binary cannot spawn
//! (missing/unprivileged) every host is treated as UP so we do not mass-trigger
//! SWITCHes; a PC with no recorded IP is not probed and counts as UP.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;

/// ClubFoundry defaults (decoded from the running app config).
pub const PING_NORMAL_INTERVAL_MS: u64 = 3000;
pub const PING_RAPID_INTERVAL_MS: u64 = 100;
pub const PING_FAIL_THRESHOLD: usize = 5;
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

/// Per-PC liveness tracking state (the ClubFoundry `pingTargets` entry).
#[derive(Clone, Default, Debug)]
pub struct PingState {
    pub fail_count: usize,
    pub rapid: bool,
}

/// Adaptive next-cycle delay: rapid cadence while any PC is in rapid mode,
/// otherwise the normal cadence (ClubFoundry `schedulePingCycle`).
pub fn next_delay_ms(states: &HashMap<String, PingState>) -> u64 {
    if states.values().any(|s| s.rapid) {
        PING_RAPID_INTERVAL_MS
    } else {
        PING_NORMAL_INTERVAL_MS
    }
}

/// One ping cycle over the tracked PCs, evaluated concurrently. Updates each
/// PC's state: a reply resets `fail_count`/`rapid`; a miss increments
/// `fail_count` and flags `rapid`. Returns the PCs confirmed down — those whose
/// `fail_count` reached `PING_FAIL_THRESHOLD`. A PC with no recorded IP is
/// skipped (fail closed); a broken ping binary is treated as up.
pub async fn ping_cycle_with(
    pcs: &[String],
    ips: &HashMap<String, String>,
    states: &mut HashMap<String, PingState>,
    ping: PingFn,
) -> Vec<String> {
    let mut tasks = Vec::new();
    for pc in pcs {
        if let Some(ip) = ips.get(pc) {
            let ip = ip.clone();
            let pc_task = pc.clone();
            let pc_key = pc.clone();
            let ping = ping.clone();
            tasks.push((
                pc_key,
                tokio::spawn(async move {
                    let res =
                        tokio::task::spawn_blocking(move || ping(&ip)).await.unwrap_or(Err(()));
                    (pc_task, res)
                }),
            ));
        }
    }
    let mut down = Vec::new();
    for (pc, handle) in tasks {
        if let Ok((_, res)) = handle.await {
            let st = states.entry(pc.clone()).or_default();
            match res {
                Ok(true) => {
                    st.fail_count = 0;
                    st.rapid = false;
                }
                Ok(false) => {
                    st.fail_count += 1;
                    st.rapid = true;
                    if st.fail_count >= PING_FAIL_THRESHOLD {
                        down.push(pc);
                    }
                }
                Err(_) => {
                    // ping binary broken -> fail closed (treat as up).
                    st.fail_count = 0;
                    st.rapid = false;
                }
            }
        }
    }
    down
}

pub async fn ping_cycle(
    pcs: &[String],
    ips: &HashMap<String, String>,
    states: &mut HashMap<String, PingState>,
) -> Vec<String> {
    ping_cycle_with(pcs, ips, states, default_ping()).await
}

/// One-shot online check used by the cycle (not the adaptive monitor loop):
/// ping each PC once; a reply means online. No recorded IP => online (fail
/// closed). Broken ping binary => online.
pub async fn online_pcs(pcs: &[String], ips: &HashMap<String, String>) -> Vec<String> {
    online_pcs_with(pcs, ips, default_ping()).await
}

pub async fn online_pcs_with(pcs: &[String], ips: &HashMap<String, String>, ping: PingFn) -> Vec<String> {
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
                    tokio::spawn(async move {
                        let res =
                            tokio::task::spawn_blocking(move || ping(&ip)).await.unwrap_or(Err(()));
                        (pc_task, res)
                    }),
                ));
            }
            None => online.push(pc.clone()),
        }
    }
    for (pc, handle) in tasks {
        if let Ok((_, res)) = handle.await {
            match res {
                Ok(true) => online.push(pc),
                Ok(false) => {} // no reply -> offline, excluded
                Err(_) => online.push(pc), // broken ping -> fail closed
            }
        }
    }
    online
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn adaptive_delay_drops_to_rapid_when_any_pc_is_rapid() {
        let mut states = HashMap::new();
        states.insert("a".into(), PingState::default());
        assert_eq!(next_delay_ms(&states), PING_NORMAL_INTERVAL_MS);
        states.get_mut("a").unwrap().rapid = true;
        assert_eq!(next_delay_ms(&states), PING_RAPID_INTERVAL_MS);
    }

    #[tokio::test]
    async fn ping_cycle_confirms_down_only_after_fail_threshold() {
        let mut ips = HashMap::new();
        ips.insert("dead".into(), "10.0.0.2".into());
        ips.insert("live".into(), "10.0.0.1".into());
        let mut states = HashMap::new();
        let down_ping: PingFn = Arc::new(|ip| Ok(ip == "10.0.0.1")); // dead ip => no reply

        // Below threshold: not confirmed down yet, but rapid flagged.
        let down = ping_cycle_with(&["dead".into(), "live".into()], &ips, &mut states, down_ping.clone()).await;
        assert!(down.is_empty());
        assert!(states["dead"].rapid);
        assert_eq!(states["dead"].fail_count, 1);
        assert_eq!(states["live"].fail_count, 0);

        // Reach the threshold on the dead PC.
        for _ in 0..PING_FAIL_THRESHOLD - 1 {
            ping_cycle_with(&["dead".into()], &ips, &mut states, down_ping.clone()).await;
        }
        let down = ping_cycle_with(&["dead".into()], &ips, &mut states, down_ping.clone()).await;
        assert_eq!(down, vec!["dead".to_string()]);
    }

    #[tokio::test]
    async fn ping_cycle_reply_resets_state() {
        let mut ips = HashMap::new();
        ips.insert("flaky".into(), "10.0.0.3".into());
        let mut states = HashMap::new();
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = n.clone();
        // first two cycles: no reply; then replies.
        let ping: PingFn = Arc::new(move |_| {
            if n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                Ok::<bool, ()>(false)
            } else {
                Ok(true)
            }
        });
        ping_cycle_with(&["flaky".into()], &ips, &mut states, ping.clone()).await;
        ping_cycle_with(&["flaky".into()], &ips, &mut states, ping.clone()).await;
        assert_eq!(states["flaky"].fail_count, 2);
        ping_cycle_with(&["flaky".into()], &ips, &mut states, ping).await;
        assert_eq!(states["flaky"].fail_count, 0);
        assert!(!states["flaky"].rapid);
    }

    #[tokio::test]
    async fn broken_ping_is_fail_closed_up() {
        let mut ips = HashMap::new();
        ips.insert("host".into(), "10.0.0.4".into());
        let mut states = HashMap::new();
        let broken: PingFn = Arc::new(|_| Err(()));
        let down = ping_cycle_with(&["host".into()], &ips, &mut states, broken).await;
        assert!(down.is_empty());
        assert_eq!(states["host"].fail_count, 0);
    }

    #[tokio::test]
    async fn online_pcs_splits_live_dead_and_fails_closed_without_ip() {
        let mut ips = HashMap::new();
        ips.insert("live".into(), "10.0.0.1".into());
        ips.insert("dead".into(), "10.0.0.2".into());
        let ping: PingFn = Arc::new(|ip| Ok(ip == "10.0.0.1"));
        let online = online_pcs_with(&["live".into(), "dead".into(), "noip".into()], &ips, ping).await;
        assert!(online.iter().any(|p| p == "live"));
        assert!(online.iter().any(|p| p == "noip"), "no-IP PC fails closed (up)");
        assert!(!online.iter().any(|p| p == "dead"));
    }
}