use crate::history;
use crate::ping;
use crate::truenas::{IscsiTarget, TrueNasApi};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::info;

/// Crash-safe JSON write: write to a temp file then atomically rename over the
/// target. A reader never sees a half-written file (rename replaces atomically
/// on Windows and POSIX). Used by every state save so a crash mid-write cannot
/// corrupt the persisted state.
pub fn write_atomic(path: &Path, data: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

/// Per-PC switch state, persisted across restarts (state machine).
/// `status`: "" (idle), "deferred" (online, switch postponed),
/// "switched" (extent re-pointed, awaiting verify), "in_sync" (verified).
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PcSwitchState {
    #[serde(default)]
    pub pending_clone: Option<String>,
    #[serde(default)]
    pub prev_extent_path: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub switched_at: Option<u64>,
    /// Expected extent serial of the new clone, recorded at switch time. VERIFY
    /// checks the extent still has this serial (identity).
    #[serde(default)]
    pub expected_extent_serial: Option<String>,
    /// Stage 2 (circuit breaker): consecutive per-PC clone/switch failures.
    /// Reset to 0 on success. ClubFoundry-style: a persistently failing PC
    /// (e.g. master snapshot gone) must not spin the cycle forever.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Stage 2: epoch seconds until which the breaker is open (PC skipped this
    /// cycle). 0 means closed.
    #[serde(default)]
    pub breaker_open_until: u64,
    /// Stage 5 (management safety): the operator explicitly confirmed this PC,
    /// so destructive operations (purge, cleanup of its clones) may act on it.
    #[serde(default)]
    pub confirmed: bool,
}

/// Stage 2: consecutive failures before the breaker opens.
pub const BREAKER_THRESHOLD: u32 = 3;
/// Stage 2: how long the breaker stays open once tripped (seconds).
pub const BREAKER_COOLDOWN_SECS: u64 = 3600;

/// Stage 2: true while the PC's breaker is open (skip it this cycle).
pub fn breaker_open(st: &PcSwitchState, now: u64) -> bool {
    st.breaker_open_until > now
}

/// Stage 2: record one failure for the PC. Opens the breaker at the threshold;
/// returns true if the breaker just tripped.
pub fn record_failure(st: &mut PcSwitchState, now: u64) -> bool {
    st.consecutive_failures = st.consecutive_failures.saturating_add(1);
    if st.consecutive_failures >= BREAKER_THRESHOLD {
        st.breaker_open_until = now.saturating_add(BREAKER_COOLDOWN_SECS);
        return true;
    }
    false
}

/// Stage 2: record success — reset the failure counter and close the breaker.
pub fn record_success(st: &mut PcSwitchState) {
    st.consecutive_failures = 0;
    st.breaker_open_until = 0;
}

/// Stage 2: drop targets whose breaker is open, so a persistently failing PC is
/// skipped for the cooldown instead of spinning the cycle every run.
pub fn filter_breaker_open(
    targets: &[IscsiTarget],
    store: &HashMap<String, PcSwitchState>,
    now: u64,
) -> Vec<IscsiTarget> {
    targets
        .iter()
        .filter(|t| {
            !store
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&t.name))
                .map(|(_, st)| breaker_open(st, now))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// Case-insensitive key lookup in the per-PC store.
fn find_key(store: &HashMap<String, PcSwitchState>, name: &str) -> Option<String> {
    store
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(k, _)| k.clone())
}

/// Stage 2: merge a cycle's per-PC results into the persistent store, preserving
/// each PC's breaker/confirmation state across the merge. PCs present in
/// `updates` succeeded (breaker reset); targets in `targets` but absent from
/// `updates` failed this cycle (breaker updated). Returns PCs whose breaker just
/// tripped, for logging.
pub fn merge_cycle_results(
    store: &mut HashMap<String, PcSwitchState>,
    targets: &[IscsiTarget],
    updates: Vec<(String, PcSwitchState)>,
    now: u64,
) -> Vec<String> {
    let updated: std::collections::HashSet<String> = updates.iter().map(|(pc, _)| pc.clone()).collect();
    let mut tripped = Vec::new();
    for (pc, mut st) in updates {
        if let Some(k) = find_key(store, &pc) {
            let old = store.get(&k).unwrap();
            st.consecutive_failures = old.consecutive_failures;
            st.breaker_open_until = old.breaker_open_until;
            st.confirmed = old.confirmed;
        }
        record_success(&mut st);
        store.insert(pc, st);
    }
    for t in targets {
        if updated.iter().any(|u| u.eq_ignore_ascii_case(&t.name)) {
            continue;
        }
        let st = match find_key(store, &t.name) {
            Some(k) => store.get_mut(&k).unwrap(),
            None => {
                store.insert(t.name.clone(), PcSwitchState::default());
                store.get_mut(&t.name).unwrap()
            }
        };
        if record_failure(st, now) {
            tripped.push(t.name.clone());
        }
    }
    tripped
}

pub fn switch_state_path() -> PathBuf {
    std::env::var("SWITCH_STATE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/switch_state.json".into())
}

pub fn load_switch_state(path: &Path) -> HashMap<String, PcSwitchState> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, PcSwitchState>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_switch_state(path: &Path, map: &HashMap<String, PcSwitchState>) {
    let data = serde_json::to_string_pretty(map).unwrap_or_default();
    if let Err(e) = write_atomic(path, &data) {
        tracing::warn!("save switch state failed: {e}");
    }
}

/// Clones created by the service (tracked by name). Cleanup and purge only
/// touch tracked clones, so manual and legacy clones (old service, hand-made)
/// survive the cleanup.
pub fn managed_clones_path() -> PathBuf {
    std::env::var("MANAGED_CLONES_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/managed_clones.json".into())
}

pub fn load_managed_clones(path: &Path) -> std::collections::HashSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|v: Vec<String>| v.into_iter().collect())
        .unwrap_or_default()
}

pub fn save_managed_clones(path: &Path, set: &std::collections::HashSet<String>) {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    let data = serde_json::to_string(&v).unwrap_or_default();
    if let Err(e) = write_atomic(path, &data) {
        tracing::warn!("save managed clones failed: {e}");
    }
}

pub fn track_clones(path: &Path, names: &[String]) {
    let mut m = load_managed_clones(path);
    for n in names {
        m.insert(n.clone());
    }
    save_managed_clones(path, &m);
}

/// Persisted last-known PC IP map: the IP
/// is harvested from iSCSI sessions and kept so a PC whose session has dropped
/// can still be ICMP-probed for liveness.
pub fn pc_ips_path() -> PathBuf {
    std::env::var("PC_IPS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/pc_ips.json".into())
}

pub fn load_pc_ips(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, String>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_pc_ips(path: &Path, map: &HashMap<String, String>) {
    let data = serde_json::to_string_pretty(map).unwrap_or_default();
    if let Err(e) = write_atomic(path, &data) {
        tracing::warn!("save pc ips failed: {e}");
    }
}

/// Source-change gate: last-seen used-bytes of the master zvol.
/// Stored so a cycle can skip minting an identical version when the master did
/// not change. `None` (first run / unreadable) => fail OPEN (treat as changed).
pub fn source_signal_path() -> PathBuf {
    std::env::var("SOURCE_SIGNAL_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/source_signal.json".into())
}

pub fn load_source_signal(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<u64>(&s).ok())
}

pub fn save_source_signal(path: &Path, v: u64) {
    let data = serde_json::to_string(&v).unwrap_or_default();
    if let Err(e) = write_atomic(path, &data) {
        tracing::warn!("save source signal failed: {e}");
    }
}

/// Source-change gate decision (ClubFoundry-style signal): changed = the last
/// snapshot pins diverged blocks (`snap_used > 0`) or the live zvol referenced
/// moved since the snapshot. Missing live referenced (API hiccup) skips instead
/// of minting a spurious version; missing snapshot info means bootstrap and
/// proceeds. A manual create forces the cycle through.
pub fn gate_skip(live_ref: Option<u64>, snap_props: Option<(u64, u64)>, manual: bool) -> bool {
    if manual {
        return false;
    }
    let live = match live_ref {
        Some(r) => r,
        None => return true,
    };
    let (snap_used, snap_ref) = match snap_props {
        Some(p) => p,
        None => return false,
    };
    let changed = snap_used > 0 || live != snap_ref;
    !changed && !manual
}

/// PCs that have EVER had an iSCSI session (persisted). A PC is "active" when it
/// has a session now or is in this set — inactive PCs (never connected, e.g. a
/// spare machine with a target but no initiator login) get no clone and are purged.
pub fn seen_pcs_path() -> PathBuf {
    std::env::var("SEEN_PCS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/seen_pcs.json".into())
}

pub fn load_seen_pcs(path: &Path) -> std::collections::HashSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<std::collections::HashSet<String>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_seen_pcs(path: &Path, set: &std::collections::HashSet<String>) {
    let data = serde_json::to_string(set).unwrap_or_default();
    if let Err(e) = write_atomic(path, &data) {
        tracing::warn!("save seen pcs failed: {e}");
    }
}

/// Purge an inactive PC: delete its clones (best-effort, force) so orphaned
/// volumes from a machine that never connects do not accumulate. Returns the
/// deleted clone names.
pub async fn purge_inactive_clones(
    api: &dyn TrueNasApi,
    pc: &str,
    managed: &std::collections::HashSet<String>,
) -> Vec<String> {
    let prefix = format!("Games/cln-{}-", pc.to_lowercase());
    let clones = api.dataset_list(&prefix).await;
    let mut deleted = Vec::new();
    for c in &clones {
        // manual / legacy clones are not ours to purge.
        if !managed.contains(c) {
            continue;
        }
        match api.dataset_delete(c).await {
            Ok(_) => deleted.push(c.clone()),
            Err(e) => tracing::warn!("purge clone {} for inactive {} failed: {e}", c, pc),
        }
    }
    deleted
}

/// Liveness of the given PCs via ICMP, replacing the
/// unreliable iSCSI-session presence check. Harvests each PC's IP from active
/// sessions into the persisted map, then pings concurrently. Returns the subset
/// of `pcs` that are UP. Fail-closed: no IP / broken ping => treated as UP.
pub async fn online_via_ping(api: &dyn TrueNasApi, pcs: &[String], ip_path: &Path) -> Vec<String> {
    let mut ips = load_pc_ips(ip_path);
    for (name, ip) in api.iscsi_session_ips().await {
        if !ip.is_empty() {
            ips.insert(name.to_lowercase(), ip);
        }
    }
    save_pc_ips(ip_path, &ips);
    ping::online_pcs(pcs, &ips).await
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Discover PCs from existing iSCSI targets on TrueNAS (no manual PC list needed).
pub async fn discover_targets(api: &dyn TrueNasApi) -> Vec<IscsiTarget> {
    api.iscsi_target_list().await
}

/// Online-aware cycle: prestage a clone for every target. Online PCs are deferred
/// (switch postponed until reconnect); offline PCs are switched now. Returns
/// per-PC state updates (pc -> PcSwitchState) for the caller to merge into the
/// persistent store.
pub async fn run_cycle_online(
    api: &dyn TrueNasApi,
    source_zvol: &str,
    targets: &[IscsiTarget],
    snapshot_name: &str,
    online: &[String],
) -> Result<Vec<(String, PcSwitchState)>, String> {
    let existing = api.snapshot_list(source_zvol).await;
    let snap = match existing.iter().find(|s| s.name == snapshot_name) {
        Some(s) => s.clone(),
        None => api.snapshot_create(source_zvol, snapshot_name).await?,
    };
    let is_online = |name: &str| online.iter().any(|o| o.eq_ignore_ascii_case(name));
    let mut updates: Vec<(String, PcSwitchState)> = Vec::new();
    for t in targets {
        let ver = snapshot_name.trim_start_matches("snp-");
        let clone_dst = format!("Games/cln-{}-{}", t.name, ver);
        if let Err(e) = api.snapshot_clone(&snap.id, &clone_dst).await {
            tracing::warn!("clone {} failed: {e}", clone_dst);
            continue;
        }
        track_clones(&managed_clones_path(), &[clone_dst.clone()]);
        let mut st = PcSwitchState {
            pending_clone: Some(clone_dst.clone()),
            ..Default::default()
        };
        // a manually created target has no extent: attach the new clone to it
        let mut extent_id = t.extent_id;
        if extent_id == 0 {
            match api.extent_create(&format!("ext-{}", t.name), &format!("zvol/{clone_dst}")).await {
                Ok(ext) => {
                    extent_id = ext.id;
                    if let Err(e) = api.targetextent_create(t.id, extent_id, 0).await {
                        tracing::warn!("targetextent create for {} failed: {e}", t.name);
                        continue;
                    }
                    if let Some(e) = api.extent_list().await.iter().find(|e| e.id == extent_id) {
                        st.expected_extent_serial = Some(e.serial.clone());
                    }
                }
                Err(e) => {
                    tracing::warn!("extent create for {} failed: {e}", t.name);
                    continue;
                }
            }
        }
        if is_online(&t.name) {
            st.status = "deferred".to_string();
        } else if let Err(e) = api.extent_update_disk(extent_id, &format!("zvol/{clone_dst}")).await {
            tracing::warn!("extent switch for {} failed: {e}", t.name);
            continue;
        } else {
            st.status = "switched".to_string();
            if !t.extent_disk.is_empty() {
                st.prev_extent_path = Some(t.extent_disk.clone());
            }
            st.switched_at = Some(now_secs());
        }
        updates.push((t.name.clone(), st));
    }
    Ok(updates)
}

/// One monitor tick (state machine):
/// - deferred PC that went offline -> switch its extent (save prev path), status=switched;
/// - switched PC back online -> VERIFY: clean the old clone, status=in_sync;
/// - switched PC still offline past timeout -> ROLLBACK extent to prev path.
/// Mutates the store; returns changed PC names.
pub async fn manage_switches(
    api: &dyn TrueNasApi,
    store: &mut HashMap<String, PcSwitchState>,
    online: &[String],
    targets: &[IscsiTarget],
    now: u64,
    buffer_minutes: u64,
) -> Vec<String> {
    let mut extents = api.extent_list().await;
    let is_online = |name: &str| online.iter().any(|o| o.eq_ignore_ascii_case(name));
    let mut changed = Vec::new();
    for (pc, state) in store.iter_mut() {
        let online_pc = is_online(pc);
        let target = targets.iter().find(|t| t.name.eq_ignore_ascii_case(pc));
        match state.status.as_str() {
            "deferred" => {
                if !online_pc {
                    if let (Some(t), Some(clone)) = (target, state.pending_clone.clone()) {
                        let prev = t.extent_disk.clone();
                        match api.extent_update_disk(t.extent_id, &format!("zvol/{clone}")).await {
                            Ok(_) => {
                                state.prev_extent_path = Some(prev);
                                state.status = "switched".to_string();
                                state.switched_at = Some(now);
                                // re-query to record the new clone's extent serial (identity).
                                extents = api.extent_list().await;
                                if let Some(ext) = extents.iter().find(|e| e.id == t.extent_id) {
                                    state.expected_extent_serial = Some(ext.serial.clone());
                                }
                                history::record(&history::history_path(), "switch", Some(pc), &format!("switched to {}", clone));
                                changed.push(pc.clone());
                            }
                            Err(e) => tracing::warn!("deferred switch for {} failed: {e}", pc),
                        }
                    }
                }
            }
            "switched" => {
                if online_pc {
                    // VERIFY: the extent must point at the new clone
                    // (disk path) AND carry the recorded serial identity.
                    let (pending, expected_serial) = (state.pending_clone.clone(), state.expected_extent_serial.clone());
                    let verified = target
                        .and_then(|t| extents.iter().find(|e| e.id == t.extent_id))
                        .map_or(false, |e| {
                            let disk_ok = pending
                                .as_deref()
                                .map_or(false, |c| e.disk.trim_start_matches("zvol/") == c);
                            let serial_ok = match (&expected_serial, e.serial.as_str()) {
                                (Some(exp), s) if !s.is_empty() => exp == s,
                                _ => true,
                            };
                            disk_ok && serial_ok
                        });
                    if verified {
                        if let Some(prev) = state.prev_extent_path.clone() {
                            let old_clone = prev.trim_start_matches("zvol/");
                            // cleanup-buffer window: a young clone is kept for rollback
                            let young = buffer_minutes > 0
                                && api.dataset_created_at(&old_clone).await
                                    .map_or(false, |c| now.saturating_sub(c) < buffer_minutes * 60);
                            if young {
                                tracing::info!("verify {}: old clone {} kept (cleanup buffer)", pc, old_clone);
                            } else {
                                match api.dataset_delete(&old_clone).await {
                                    Ok(_) => info!("verified {}: cleaned old clone {}", pc, old_clone),
                                    Err(e) => tracing::warn!("cleanup old clone for {} failed: {e}", pc),
                                }
                            }
                        }
                        state.status = "in_sync".to_string();
                        state.pending_clone = None;
                        // keep the rollback point after verify (ClubFoundry-style):
                        // a problem after verify can still be undone
                        state.expected_extent_serial = None;
                        state.switched_at = None;
                        history::record(&history::history_path(), "verify", Some(pc), "verified; old clone cleaned");
                        changed.push(pc.clone());
                    } else {
                        tracing::warn!("verify for {} pending (extent disk/serial mismatch)", pc);
                    }
                } else if let Some(at) = state.switched_at {
                    // ROLLBACK on timeout: switched but PC never reconnected (24h).
                    if now.saturating_sub(at) > 24 * 3600 {
                        if let (Some(t), Some(prev)) = (target, state.prev_extent_path.clone()) {
                            match api.extent_update_disk(t.extent_id, &prev).await {
                                Ok(_) => {
                                    tracing::warn!("rolled back {} to previous clone (timeout)", pc);
                                    state.status = "deferred".to_string();
                                    // drop the pending clone, else the next tick
                                    // switches to it again and undoes the rollback
                                    state.pending_clone = None;
                                    state.switched_at = None;
                                    history::record(&history::history_path(), "rollback", Some(pc), "rolled back to previous clone (timeout)");
                                    changed.push(pc.clone());
                                }
                                Err(e) => tracing::warn!("rollback for {} failed: {e}", pc),
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    changed
}

/// Roll a PC back to its previous clone. The rollback point survives verify
/// (ClubFoundry-style), so a problem after verify can be undone; the caller
/// persists the store afterwards.
pub async fn rollback_to_prev(
    api: &dyn TrueNasApi,
    store: &mut HashMap<String, PcSwitchState>,
    pc: &str,
    targets: &[IscsiTarget],
) -> Result<String, String> {
    let st = store.get_mut(pc).ok_or_else(|| format!("no switch state for {pc}"))?;
    let prev = st
        .prev_extent_path
        .clone()
        .ok_or_else(|| format!("no rollback point for {pc}"))?;
    let t = targets
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(pc))
        .ok_or_else(|| format!("no target for {pc}"))?;
    api.extent_update_disk(t.extent_id, &prev).await?;
    st.status = "deferred".to_string();
    st.pending_clone = None;
    st.switched_at = None;
    history::record(&history::history_path(), "rollback", Some(pc), &format!("manual rollback to {}", prev));
    Ok(prev)
}

/// Состояние одного ПК: на каком снапшоте мастера он сейчас.
#[derive(Debug, Clone)]
pub struct PcState {
    pub name: String,
    pub current_version: Option<String>,
}

/// Discover PC names from iSCSI initiator groups (comment or initiators).
pub async fn discover_pcs(api: &dyn TrueNasApi) -> Vec<String> {
    let groups = api.iscsi_initiator_list().await;
    let mut pcs = Vec::new();
    for g in groups {
        if !g.comment.trim().is_empty() {
            let c = g.comment.trim().to_string();
            // purely numeric comments are registry ids, not PC names
            if !c.chars().all(|ch| ch.is_ascii_digit()) {
                pcs.push(c);
            }
        } else {
            for i in &g.initiators {
                // an IQN ends with the host name: keep that segment only
                pcs.push(i.rsplit(':').next().unwrap_or(i).to_string());
            }
        }
    }
    pcs
}

/// For each PC that has NO iSCSI target yet, create the full chain:
/// clone ZVOL -> extent -> target -> targetextent. Skips PCs that already have a target.
/// `snapshot_id` is the master snapshot to clone from.
pub async fn ensure_targets(
    api: &dyn TrueNasApi,
    _source_zvol: &str,
    pcs: &[String],
    existing_target_names: &[String],
    snapshot_id: &str,
) -> Result<Vec<String>, String> {
    let mut created = Vec::new();
    for pc in pcs {
        if existing_target_names.iter().any(|t| t.eq_ignore_ascii_case(pc)) {
            continue;
        }
        let clone_dst = format!("Games/cln-{}", pc.to_lowercase());
        api.snapshot_clone(snapshot_id, &clone_dst).await?;
        let ext = api
            .extent_create(&format!("ext-{}", pc), &format!("zvol/{clone_dst}"))
            .await?;
        let tgt = api.target_create(pc).await?;
        api.targetextent_create(tgt.id, ext.id, 0).await?;
        created.push(pc.clone());
    }
    Ok(created)
}

/// Очистка (опциональная, по флагу): удалить СТАРЫЕ АВТОМАТИЧЕСКИЕ снапшоты
/// мастера (`snp-*`), которые ни один ПК не использует сейчас. Ручные снапшоты
/// (с любым другим именем — `B2X9` и т.п.) НЕ трогаются.
pub async fn cleanup_unused(
    api: &dyn TrueNasApi,
    dataset: &str,
    pc_states: &[PcState],
) -> Result<Vec<String>, String> {
    let all = api.snapshot_list(dataset).await;
    let used: std::collections::HashSet<String> = pc_states
        .iter()
        .filter_map(|s| s.current_version.clone())
        .collect();
    let to_delete: Vec<String> = all
        .iter()
        .map(|s| s.name.clone())
        // only auto snapshots (snp-*) are candidates; manual ones are kept.
        .filter(|name| name.starts_with("snp-") && !used.contains(name))
        .collect();
    // one failed delete (e.g. snapshot still has dependent clones) must not
    // stop the rest of the cleanup.
    let mut deleted = Vec::new();
    for name in &to_delete {
        match api.snapshot_delete(&format!("{dataset}@{name}")).await {
            Ok(_) => deleted.push(name.clone()),
            Err(e) => tracing::warn!("delete snapshot {} failed: {e}", name),
        }
    }
    Ok(deleted)
}

/// Delete clone ZVOLs that no iSCSI extent references anymore (PC switched to a
/// newer clone; the old one is orphaned). `prefix` filters clones, e.g. "Games/cln-".
/// `keep_version` is the current cycle's version: clones of that version are never
/// deleted, because the PC has not connected to them yet (it reconnects on reboot).
/// `buffer_minutes` is the cleanup buffer: a clone younger than this
/// window is kept even if unreferenced, so a rollback within the window is possible.
/// Cap of clone deletes per cleanup pass; the rest waits for the next cycle.
const MAX_CLEANUP_DELETES_PER_CYCLE: usize = 20;

pub async fn cleanup_unused_clones(
    api: &dyn TrueNasApi,
    prefix: &str,
    keep_version: &str,
    buffer_minutes: u64,
    managed: &std::collections::HashSet<String>,
    keep_paths: &std::collections::HashSet<String>,
) -> Result<Vec<String>, String> {
    let clones = api.dataset_list(prefix).await;
    let extents = api.extent_list().await;
    info!("clone cleanup: {} clones found, {} extents", clones.len(), extents.len());
    // compare by ZFS path without the "zvol/" prefix, so the extent's disk
    // format doesn't matter (some TrueNAS versions omit the prefix).
    let used: std::collections::HashSet<String> = extents
        .iter()
        .map(|e| e.disk.trim_start_matches("zvol/").to_string())
        .collect();
    let keep_suffix = format!("-{}", keep_version);
    let now = now_secs();
    let mut deleted = Vec::new();
    for c in &clones {
        // keep the just-created clone (PC hasn't connected yet) ...
        if c.ends_with(&keep_suffix) {
            continue;
        }
        // ... and anything an extent still references.
        if used.contains(c) {
            continue;
        }
        // ... and rollback points kept for post-verify rollback.
        if keep_paths.contains(c) {
            continue;
        }
        // ... and anything not created by the service (manual / legacy clones).
        if !managed.contains(c) {
            continue;
        }
        // ... and anything inside the cleanup-buffer window (rollback safety).
        if buffer_minutes > 0 {
            if let Some(created) = api.dataset_created_at(c).await {
                if now.saturating_sub(created) < buffer_minutes * 60 {
                    continue;
                }
            }
        }
        // one failed delete must not stop the rest of the cleanup.
        match api.dataset_delete(c).await {
            Ok(_) => deleted.push(c.clone()),
            Err(e) => tracing::warn!("delete clone {} failed: {e}", c),
        }
        if deleted.len() >= MAX_CLEANUP_DELETES_PER_CYCLE {
            tracing::warn!("cleanup cap reached ({}); the rest waits for the next cycle", deleted.len());
            break;
        }
    }
    Ok(deleted)
}

/// Stage 3: reconciliation pass (self-heal). For each managed target whose extent
/// points at a clone dataset that no longer exists on TrueNAS, recreate the clone
/// from the master snapshot and re-point the extent, so a clone deleted
/// out-of-band does not leave the PC stranded on a missing disk. Capped per pass
/// to avoid a repair storm. Returns the healed PC names.
pub async fn reconcile(
    api: &dyn TrueNasApi,
    source_zvol: &str,
    targets: &[IscsiTarget],
    snapshot_name: &str,
    max_fixes: usize,
) -> Vec<String> {
    let mut healed = Vec::new();
    let datasets: std::collections::HashSet<String> = api.dataset_list("Games/cln-").await.into_iter().collect();
    let snap = api.snapshot_list(source_zvol).await.into_iter().find(|s| s.name == snapshot_name);
    for t in targets {
        if healed.len() >= max_fixes {
            break;
        }
        let disk = t.extent_disk.trim_start_matches("zvol/").to_string();
        if disk.is_empty() || disk.eq_ignore_ascii_case(source_zvol) || t.extent_id == 0 {
            continue;
        }
        if datasets.iter().any(|d| d.eq_ignore_ascii_case(&disk)) {
            continue; // clone present, extent consistent.
        }
        // clone missing: recreate from the master snapshot, then re-point extent.
        let Some(s) = snap.as_ref() else { continue };
        if api.snapshot_clone(&s.id, &disk).await.is_err() {
            continue;
        }
        if api.extent_update_disk(t.extent_id, &format!("zvol/{disk}")).await.is_ok() {
            info!("reconcile {}: recreated missing clone {} and re-pointed extent", t.name, disk);
            history::record(
                &history::history_path(),
                "reconcile",
                Some(&t.name),
                &format!("recreated missing clone {disk}"),
            );
            healed.push(t.name.clone());
        }
    }
    healed
}

pub fn receipt_path() -> PathBuf {
    std::env::var("RECEIPT_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/receipt.json".into())
}

/// Stage 4: record a receipt of the current iSCSI structure (target -> extent ->
/// clone) and the master snapshot list BEFORE a destructive cleanup, so the
/// operator can see what was there and what cleanup removed. Overwritten each
/// pass (bounded); returns the receipt for the caller.
pub async fn record_receipt(api: &dyn TrueNasApi, source_zvol: &str, path: &Path) -> serde_json::Value {
    let targets = api.iscsi_target_list().await;
    let extents = api.extent_list().await;
    let clones = api.dataset_list("Games/cln-").await;
    let snaps = api.snapshot_list(source_zvol).await;
    let receipt = serde_json::json!({
        "at": now_secs(),
        "source_zvol": source_zvol,
        "targets": targets.iter().map(|t| serde_json::json!({ "id": t.id, "name": t.name, "extent_id": t.extent_id, "extent_disk": t.extent_disk })).collect::<Vec<_>>(),
        "extents": extents.iter().map(|e| serde_json::json!({ "id": e.id, "name": e.name, "disk": e.disk })).collect::<Vec<_>>(),
        "clones": clones,
        "snapshots": snaps.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
    });
    if let Err(e) = write_atomic(path, &serde_json::to_string_pretty(&receipt).unwrap_or_default()) {
        tracing::warn!("receipt write failed: {e}");
    }
    receipt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::truenas::{Extent, IscsiInitiator, MockTrueNas, Snapshot};

    fn two_targets() -> Vec<IscsiTarget> {
        vec![
            IscsiTarget { id: 1, name: "pc1".into(), iqn: "iqn.pc1".into(), extent_id: 10, extent_disk: "zvol/old1".into() },
            IscsiTarget { id: 2, name: "pc2".into(), iqn: "iqn.pc2".into(), extent_id: 20, extent_disk: "zvol/old2".into() },
        ]
    }

    #[tokio::test]
    async fn cycle_creates_snapshot_and_switches_each_target() {
        let m = MockTrueNas::default();
        let updates = run_cycle_online(&m, "Games/zvolnew", &two_targets(), "snp-test", &[]).await.unwrap();
        assert_eq!(updates.len(), 2);
        assert!(updates.iter().all(|(_, st)| st.status == "switched"));

        let calls = m.calls.lock().unwrap();
        // snapshot_list + snapshot_create + (snapshot_clone + extent_update_disk) * 2 = 2 + 4 = 6
        assert_eq!(calls.len(), 6);
        assert!(calls[0].contains("snapshot_list"));
        assert!(calls[1].contains("snapshot_create"));
        assert!(calls[2].contains("snapshot_clone"));
        assert!(calls[3].contains("extent_update_disk"));
        // переключение указало на новый клон (уникальное имя на цикл)
        assert!(calls.iter().any(|c| c.contains("extent_update_disk e10 -> zvol/Games/cln-pc1-test")));
        assert!(calls.iter().any(|c| c.contains("extent_update_disk e20 -> zvol/Games/cln-pc2-test")));
    }

    #[tokio::test]
    async fn cycle_is_idempotent_reuses_existing_snapshot() {
        let m = MockTrueNas::default();
        *m.snapshots.lock().unwrap() =
            vec![Snapshot { id: "Games/zvolnew@snp-dup".into(), name: "snp-dup".into() }];
        let updates = run_cycle_online(&m, "Games/zvolnew", &two_targets(), "snp-dup", &[]).await.unwrap();
        assert_eq!(updates.len(), 2);
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("snapshot_create")), "повторный запуск не плодит снапшот");
        assert!(calls.iter().any(|c| c.contains("snapshot_clone")));
        assert!(calls.iter().any(|c| c.contains("extent_update_disk")));
    }

    #[tokio::test]
    async fn cycle_with_no_targets_only_snapshots() {
        let m = MockTrueNas::default();
        let updates = run_cycle_online(&m, "Games/zvolnew", &[], "snp-x", &[]).await.unwrap();
        assert!(updates.is_empty());
        let calls = m.calls.lock().unwrap();
        // snapshot_list + snapshot_create, без клонов/переключений
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn gate_skip_distinguishes_unchanged_from_api_hiccup() {
        assert!(gate_skip(Some(100), Some((0, 100)), false)); // provable no-op: skip
        assert!(!gate_skip(Some(100), Some((0, 100)), true)); // manual forces
        assert!(!gate_skip(Some(101), Some((0, 100)), false)); // referenced moved: changed
        assert!(!gate_skip(Some(100), Some((50, 100)), false)); // snap used > 0: changed
        assert!(gate_skip(None, Some((0, 100)), false)); // hiccup: skip, do not mint
        assert!(!gate_skip(None, Some((0, 100)), true)); // manual forces
        assert!(!gate_skip(Some(100), None, false)); // bootstrap: proceed
    }

    #[tokio::test]
    async fn run_cycle_online_defers_online_switches_offline() {
        let m = MockTrueNas::default();
        let targets = two_targets(); // pc1 (extent 10), pc2 (extent 20)
        let updates = run_cycle_online(&m, "Games/zvolnew", &targets, "snp-t", &["pc1".to_string()])
            .await
            .unwrap();
        let map: std::collections::HashMap<String, PcSwitchState> = updates.into_iter().collect();
        // pc1 online -> deferred (extent NOT switched), pending clone recorded.
        assert_eq!(map["pc1"].status, "deferred");
        assert!(map["pc1"].pending_clone.is_some());
        // pc2 offline -> switched (extent switched, prev path saved).
        assert_eq!(map["pc2"].status, "switched");
        assert!(map["pc2"].prev_extent_path.is_some());
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.contains("extent_update_disk e20")), "pc2 switched");
        assert!(!calls.iter().any(|c| c.contains("extent_update_disk e10")), "pc1 deferred");
        assert!(calls.iter().any(|c| c.contains("snapshot_clone")), "clones prestaged");
    }

    #[tokio::test]
    async fn manage_switches_deferred_offline_switches() {
        let m = MockTrueNas::default();
        let targets = two_targets(); // pc1 extent 10, extent_disk zvol/old1
        let mut store = std::collections::HashMap::new();
        store.insert(
            "pc1".to_string(),
            PcSwitchState {
                pending_clone: Some("Games/cln-pc1-2".into()),
                status: "deferred".into(),
                ..Default::default()
            },
        );
        // pc1 offline -> switch extent to pending clone, save prev path.
        manage_switches(&m, &mut store, &[], &targets, now_secs(), 0).await;
        assert_eq!(store["pc1"].status, "switched");
        assert_eq!(store["pc1"].prev_extent_path.as_deref(), Some("zvol/old1"));
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.contains("extent_update_disk e10 -> zvol/Games/cln-pc1-2")));
    }

    #[tokio::test]
    async fn manage_switches_verify_cleans_old_clone() {
        let m = MockTrueNas::default();
        let targets = two_targets(); // pc1 extent_id 10
        // extent points at the new clone with the recorded serial identity.
        *m.extents.lock().unwrap() = vec![Extent {
            id: 10,
            name: "e10".into(),
            disk: "zvol/Games/cln-pc1-2".into(),
            serial: "ser1".into(),
            naa: String::new(),
        }];
        let mut store = std::collections::HashMap::new();
        store.insert(
            "pc1".to_string(),
            PcSwitchState {
                pending_clone: Some("Games/cln-pc1-2".into()),
                prev_extent_path: Some("zvol/Games/cln-pc1-1".into()),
                status: "switched".into(),
                switched_at: Some(now_secs()),
                expected_extent_serial: Some("ser1".into()),
                ..Default::default()
            },
        );
        // pc1 online + extent disk/serial match -> VERIFY passes: clean old clone, in_sync.
        manage_switches(&m, &mut store, &["pc1".to_string()], &targets, now_secs(), 0).await;
        assert_eq!(store["pc1"].status, "in_sync");
        assert!(store["pc1"].prev_extent_path.is_some(), "rollback point kept after verify");
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c == "dataset_delete Games/cln-pc1-1"), "old clone cleaned");
    }

    #[tokio::test]
    async fn rollback_to_prev_switches_extent_back() {
        let m = MockTrueNas::default();
        let targets = two_targets();
        let mut store = std::collections::HashMap::new();
        store.insert(
            "pc1".to_string(),
            PcSwitchState {
                pending_clone: None,
                prev_extent_path: Some("zvol/Games/cln-pc1-1".into()),
                status: "in_sync".to_string(),
                ..Default::default()
            },
        );
        rollback_to_prev(&m, &mut store, "pc1", &targets).await.unwrap();
        assert_eq!(store["pc1"].status, "deferred");
        assert!(store["pc1"].pending_clone.is_none());
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c == "extent_update_disk e10 -> zvol/Games/cln-pc1-1"));
    }

    #[tokio::test]
    async fn manage_switches_verify_fails_on_serial_mismatch() {
        let m = MockTrueNas::default();
        let targets = two_targets();
        // extent still on the OLD clone (switch didn't take effect) -> verify fails.
        *m.extents.lock().unwrap() = vec![Extent {
            id: 10,
            name: "e10".into(),
            disk: "zvol/Games/cln-pc1-1".into(),
            serial: "oldser".into(),
            naa: String::new(),
        }];
        let mut store = std::collections::HashMap::new();
        store.insert(
            "pc1".to_string(),
            PcSwitchState {
                pending_clone: Some("Games/cln-pc1-2".into()),
                prev_extent_path: Some("zvol/Games/cln-pc1-0".into()),
                status: "switched".into(),
                switched_at: Some(now_secs()),
                expected_extent_serial: Some("ser1".into()),
                ..Default::default()
            },
        );
        manage_switches(&m, &mut store, &["pc1".to_string()], &targets, now_secs(), 0).await;
        // not verified -> stays switched, old clone NOT cleaned.
        assert_eq!(store["pc1"].status, "switched");
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("dataset_delete")), "old clone kept (not verified)");
    }

    #[tokio::test]
    async fn cleanup_deletes_unused_snapshots() {
        let m = MockTrueNas::default();
        *m.snapshots.lock().unwrap() = vec![
            Snapshot { id: "s1".into(), name: "snp-1".into() },
            Snapshot { id: "s2".into(), name: "snp-2".into() },
            Snapshot { id: "s3".into(), name: "snp-3".into() },
        ];
        let states = vec![PcState { name: "pc1".into(), current_version: Some("snp-2".into()) }];
        let deleted = cleanup_unused(&m, "Games/zvolnew", &states).await.unwrap();
        assert_eq!(deleted, vec!["snp-1".to_string(), "snp-3".to_string()]);
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c == "snapshot_delete Games/zvolnew@snp-1"));
        assert!(calls.iter().any(|c| c == "snapshot_delete Games/zvolnew@snp-3"));
        assert!(!calls.iter().any(|c| c.contains("snp-2")));
    }

    #[tokio::test]
    async fn cleanup_keeps_manual_snapshots() {
        let m = MockTrueNas::default();
        *m.snapshots.lock().unwrap() = vec![
            Snapshot { id: "s1".into(), name: "snp-1".into() },
            Snapshot { id: "s2".into(), name: "snp-2".into() },
            Snapshot { id: "m1".into(), name: "B2X9".into() },
            Snapshot { id: "m2".into(), name: "B2X23".into() },
        ];
        let states = vec![PcState { name: "pc1".into(), current_version: Some("snp-2".into()) }];
        let deleted = cleanup_unused(&m, "Games/zvolnew", &states).await.unwrap();
        // only old auto snp-1 removed; manual B2X* untouched, current snp-2 kept.
        assert_eq!(deleted, vec!["snp-1".to_string()]);
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("B2X")));
        assert!(!calls.iter().any(|c| c.contains("snp-2")));
    }

    #[tokio::test]
    async fn cleanup_keeps_all_when_all_used() {
        let m = MockTrueNas::default();
        *m.snapshots.lock().unwrap() = vec![
            Snapshot { id: "s1".into(), name: "snp-1".into() },
            Snapshot { id: "s2".into(), name: "snp-2".into() },
        ];
        let states = vec![
            PcState { name: "pc1".into(), current_version: Some("snp-1".into()) },
            PcState { name: "pc2".into(), current_version: Some("snp-2".into()) },
        ];
        let deleted = cleanup_unused(&m, "Games/zvolnew", &states).await.unwrap();
        assert!(deleted.is_empty());
    }

    #[tokio::test]
    async fn discover_targets_returns_listed() {
        let m = MockTrueNas::default();
        *m.targets.lock().unwrap() = two_targets();
        let found = discover_targets(&m).await;
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "pc1");
    }

    #[tokio::test]
    async fn discover_pcs_from_initiators() {
        let m = MockTrueNas::default();
        *m.initiators.lock().unwrap() = vec![
            IscsiInitiator { id: 1, initiators: vec!["b2x24".into()], comment: "B2X24".into() },
            IscsiInitiator { id: 2, initiators: vec!["b2x23".into()], comment: "B2X23".into() },
        ];
        let pcs = discover_pcs(&m).await;
        assert_eq!(pcs, vec!["B2X24".to_string(), "B2X23".to_string()]);
    }

    #[tokio::test]
    async fn ensure_targets_creates_only_for_pcs_without_targets() {
        let m = MockTrueNas::default();
        let pcs = vec!["pc1".to_string(), "pc2".to_string()];
        let existing = vec!["pc1".to_string()]; // pc1 already has a target
        let created = ensure_targets(&m, "Games/zvolnew", &pcs, &existing, "Games/zvolnew@snp-1")
            .await
            .unwrap();
        assert_eq!(created, vec!["pc2".to_string()]); // only pc2 created
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.contains("target_create pc2")));
        assert!(!calls.iter().any(|c| c.contains("target_create pc1"))); // pc1 skipped
    }

    #[tokio::test]
    async fn cleanup_unused_clones_deletes_unreferenced() {
        let m = MockTrueNas::default();
        *m.datasets.lock().unwrap() = vec![
            "Games/cln-pc1-1".to_string(),
            "Games/cln-pc1-2".to_string(),
            "Games/cln-pc2-1".to_string(),
        ];
        *m.extents.lock().unwrap() = vec![
            Extent { id: 1, name: "e1".into(), disk: "zvol/Games/cln-pc1-2".into(), serial: String::new(), naa: String::new() },
            Extent { id: 2, name: "e2".into(), disk: "zvol/Games/cln-pc2-1".into(), serial: String::new(), naa: String::new() },
        ];
        let managed: std::collections::HashSet<String> =
            ["Games/cln-pc1-1", "Games/cln-pc1-2", "Games/cln-pc2-1"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "2", 0, &managed, &std::collections::HashSet::new()).await.unwrap();
        // cln-pc1-1 orphaned (extent points at pc1-2) -> deleted.
        // cln-pc1-2 referenced -> kept. cln-pc2-1 referenced -> kept.
        assert_eq!(deleted, vec!["Games/cln-pc1-1".to_string()]);
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c == "dataset_delete Games/cln-pc1-1"));
        assert!(!calls.iter().any(|c| c == "dataset_delete Games/cln-pc1-2"));
    }

    #[tokio::test]
    async fn cleanup_keeps_current_version_clone() {
        let m = MockTrueNas::default();
        *m.datasets.lock().unwrap() = vec![
            "Games/cln-pc1-3".to_string(), // current version, NOT referenced yet
        ];
        *m.extents.lock().unwrap() = vec![]; // no extent points at it (switch pending)
        let managed: std::collections::HashSet<String> = ["Games/cln-pc1-3"].iter().map(|s| s.to_string()).collect();
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "3", 0, &managed, &std::collections::HashSet::new()).await.unwrap();
        // just-created clone is kept even though no extent references it yet.
        assert!(deleted.is_empty());
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("dataset_delete")));
    }

    #[tokio::test]
    async fn cleanup_buffer_keeps_young_orphan() {
        let m = MockTrueNas::default();
        *m.datasets.lock().unwrap() = vec!["Games/cln-pc1-1".to_string()];
        *m.extents.lock().unwrap() = vec![]; // orphaned
        *m.created_at.lock().unwrap() = Some(now_secs() - 60); // created 60s ago
        let managed: std::collections::HashSet<String> = ["Games/cln-pc1-1"].iter().map(|s| s.to_string()).collect();
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "9", 30, &managed, &std::collections::HashSet::new()).await.unwrap();
        // younger than the 30-minute buffer -> kept (rollback window).
        assert!(deleted.is_empty());
    }

    #[tokio::test]
    async fn cleanup_buffer_deletes_old_orphan() {
        let m = MockTrueNas::default();
        *m.datasets.lock().unwrap() = vec!["Games/cln-pc1-1".to_string()];
        *m.extents.lock().unwrap() = vec![]; // orphaned
        *m.created_at.lock().unwrap() = Some(now_secs() - 3600); // created 1h ago
        let managed: std::collections::HashSet<String> = ["Games/cln-pc1-1"].iter().map(|s| s.to_string()).collect();
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "9", 30, &managed, &std::collections::HashSet::new()).await.unwrap();
        // older than the buffer -> deleted.
        assert_eq!(deleted, vec!["Games/cln-pc1-1".to_string()]);
    }

    #[tokio::test]
    async fn discover_pcs_skips_numeric_comments() {
        let m = MockTrueNas::default();
        *m.initiators.lock().unwrap() = vec![
            IscsiInitiator { id: 1, initiators: vec![], comment: "1".to_string() },
            IscsiInitiator { id: 2, initiators: vec!["iqn.2005-01.x:b2x1".to_string()], comment: "b2x1".to_string() },
            IscsiInitiator { id: 3, initiators: vec!["iqn.2005-01.x:b2x2".to_string()], comment: "".to_string() },
        ];
        let pcs = discover_pcs(&m).await;
        // comment wins; empty comment falls back to the IQN host segment
        assert_eq!(pcs, vec!["b2x1".to_string(), "b2x2".to_string()]);
    }

    #[tokio::test]
    async fn cycle_attaches_extent_to_bare_target() {
        let m = MockTrueNas::default();
        let targets = vec![IscsiTarget {
            id: 5,
            name: "pc9".into(),
            iqn: "iqn.pc9".into(),
            extent_id: 0,
            extent_disk: "".into(),
        }];
        let updates = run_cycle_online(&m, "Games/zvolnew", &targets, "snp-1", &[]).await.unwrap();
        assert_eq!(updates[0].1.status, "switched");
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.contains("extent_create ext-pc9")));
        assert!(calls.iter().any(|c| c.contains("targetextent_create")));
    }

    #[tokio::test]
    async fn cleanup_caps_deletes_per_cycle() {
        let m = MockTrueNas::default();
        let ds: Vec<String> = (0..25).map(|i| format!("Games/cln-pc1-{i}")).collect();
        *m.datasets.lock().unwrap() = ds;
        *m.extents.lock().unwrap() = vec![];
        *m.created_at.lock().unwrap() = Some(now_secs() - 3600);
        let managed: std::collections::HashSet<String> =
            (0..25).map(|i| format!("Games/cln-pc1-{i}")).collect();
        let deleted =
            cleanup_unused_clones(&m, "Games/cln-", "9", 30, &managed, &std::collections::HashSet::new())
                .await
                .unwrap();
        // 25 clones, one is the keep-version (-9) -> 24 candidates, cap 20.
        assert_eq!(deleted.len(), MAX_CLEANUP_DELETES_PER_CYCLE);
    }

    #[tokio::test]
    async fn cleanup_keeps_untracked_manual_clone() {
        let m = MockTrueNas::default();
        *m.datasets.lock().unwrap() = vec![
            "Games/cln-pc1-1".to_string(),      // tracked orphan, old -> deleted
            "Games/cln-manual-keep".to_string(), // manual / legacy: untracked -> kept
        ];
        *m.extents.lock().unwrap() = vec![];
        *m.created_at.lock().unwrap() = Some(now_secs() - 3600);
        let managed: std::collections::HashSet<String> = ["Games/cln-pc1-1"].iter().map(|s| s.to_string()).collect();
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "9", 30, &managed, &std::collections::HashSet::new()).await.unwrap();
        assert_eq!(deleted, vec!["Games/cln-pc1-1".to_string()]);
    }

    #[test]
    fn write_atomic_creates_file_with_full_content() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("atomic-test");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        write_atomic(&path, "{\"a\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":1}");
        // overwrite replaces atomically, no leftover temp.
        write_atomic(&path, "{\"a\":2}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2}");
        assert!(!path.with_extension("tmp").exists(), "temp renamed away");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn breaker_opens_at_threshold_and_resets_on_success() {
        let mut st = PcSwitchState::default();
        let now = 1000;
        assert!(!breaker_open(&st, now));
        record_failure(&mut st, now);
        record_failure(&mut st, now);
        assert_eq!(st.consecutive_failures, 2);
        assert!(!breaker_open(&st, now), "below threshold");
        record_failure(&mut st, now);
        assert!(breaker_open(&st, now), "opened at threshold");
        assert!(st.breaker_open_until > now);
        record_success(&mut st);
        assert_eq!(st.consecutive_failures, 0);
        assert!(!breaker_open(&st, now), "closed after success");
        // breaker expires after cooldown.
        st.breaker_open_until = now + 10;
        assert!(breaker_open(&st, now + 5));
        assert!(!breaker_open(&st, now + 11));
    }

    #[test]
    fn filter_breaker_open_drops_only_open_pcs() {
        let targets = vec![
            IscsiTarget { id: 1, name: "a".into(), iqn: String::new(), extent_id: 0, extent_disk: String::new() },
            IscsiTarget { id: 2, name: "b".into(), iqn: String::new(), extent_id: 0, extent_disk: String::new() },
        ];
        let mut store = HashMap::new();
        store.insert("a".to_string(), PcSwitchState { breaker_open_until: 9999, ..Default::default() });
        let kept = filter_breaker_open(&targets, &store, 1000);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "b");
    }

    #[test]
    fn merge_cycle_results_preserves_confirmed_and_resets_breaker_on_success() {
        let targets = vec![
            IscsiTarget { id: 1, name: "a".into(), iqn: String::new(), extent_id: 0, extent_disk: String::new() },
            IscsiTarget { id: 2, name: "b".into(), iqn: String::new(), extent_id: 0, extent_disk: String::new() },
        ];
        let mut store = HashMap::new();
        store.insert(
            "a".to_string(),
            PcSwitchState { confirmed: true, consecutive_failures: 1, breaker_open_until: 5000, ..Default::default() },
        );
        // "a" succeeded (in updates), "b" failed (not in updates).
        let updates = vec![(
            "a".to_string(),
            PcSwitchState { status: "switched".into(), ..Default::default() },
        )];
        let tripped = merge_cycle_results(&mut store, &targets, updates, 1000);
        // a: confirmed preserved, breaker reset by success.
        assert!(store["a"].confirmed);
        assert_eq!(store["a"].consecutive_failures, 0);
        assert_eq!(store["a"].breaker_open_until, 0);
        assert_eq!(store["a"].status, "switched");
        // b: failed once, below threshold -> breaker not tripped.
        assert_eq!(store["b"].consecutive_failures, 1);
        assert!(tripped.is_empty());
    }

    #[test]
    fn merge_cycle_results_trips_breaker_after_threshold_failures() {
        let targets = vec![IscsiTarget { id: 1, name: "a".into(), iqn: String::new(), extent_id: 0, extent_disk: String::new() }];
        let mut store = HashMap::new();
        // two prior failures already recorded.
        store.insert("a".to_string(), PcSwitchState { consecutive_failures: 2, ..Default::default() });
        let tripped = merge_cycle_results(&mut store, &targets, vec![], 1000);
        assert_eq!(tripped, vec!["a".to_string()]);
        assert!(breaker_open(&store["a"], 1000));
    }

    #[tokio::test]
    async fn reconcile_recreates_missing_clone_and_repoints_extent() {
        let m = MockTrueNas::default();
        *m.snapshots.lock().unwrap() = vec![Snapshot { id: "Games/zvolnew@snp-5".into(), name: "snp-5".into() }];
        *m.datasets.lock().unwrap() = vec![]; // clone missing
        let targets = vec![IscsiTarget {
            id: 1, name: "pc1".into(), iqn: String::new(), extent_id: 10,
            extent_disk: "zvol/Games/cln-pc1-5".into(),
        }];
        let healed = reconcile(&m, "Games/zvolnew", &targets, "snp-5", 5).await;
        assert_eq!(healed, vec!["pc1".to_string()]);
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.contains("snapshot_clone Games/zvolnew@snp-5 -> Games/cln-pc1-5")));
        assert!(calls.iter().any(|c| c.contains("extent_update_disk e10 -> zvol/Games/cln-pc1-5")));
    }

    #[tokio::test]
    async fn reconcile_skips_present_clone() {
        let m = MockTrueNas::default();
        *m.snapshots.lock().unwrap() = vec![Snapshot { id: "Games/zvolnew@snp-5".into(), name: "snp-5".into() }];
        *m.datasets.lock().unwrap() = vec!["Games/cln-pc1-5".to_string()]; // present
        let targets = vec![IscsiTarget {
            id: 1, name: "pc1".into(), iqn: String::new(), extent_id: 10,
            extent_disk: "zvol/Games/cln-pc1-5".into(),
        }];
        let healed = reconcile(&m, "Games/zvolnew", &targets, "snp-5", 5).await;
        assert!(healed.is_empty());
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("snapshot_clone")), "present clone not recreated");
    }

    #[tokio::test]
    async fn record_receipt_writes_structure_file() {
        let m = MockTrueNas::default();
        *m.targets.lock().unwrap() = vec![IscsiTarget {
            id: 1, name: "pc1".into(), iqn: String::new(), extent_id: 10,
            extent_disk: "zvol/Games/cln-pc1-5".into(),
        }];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("receipt-test");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("receipt.json");
        let r = record_receipt(&m, "Games/zvolnew", &path).await;
        assert_eq!(r["source_zvol"].as_str(), Some("Games/zvolnew"));
        assert!(path.exists(), "receipt file written");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
