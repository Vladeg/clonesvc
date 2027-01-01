use axum::{
    extract::State,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use clonesvc::config::Config;
use clonesvc::engine::{
    cleanup_unused, cleanup_unused_clones, discover_pcs, discover_targets, ensure_targets,
    load_managed_clones, load_pc_ips, load_seen_pcs, load_switch_state,
    manage_switches, managed_clones_path, now_secs, online_via_ping, pc_ips_path,
    purge_inactive_clones, run_cycle_online, save_managed_clones, save_pc_ips, save_seen_pcs,
    save_switch_state, seen_pcs_path, switch_state_path,
    PcState, PcSwitchState,
};
use clonesvc::ping::{next_delay_ms, ping_cycle, PingState};
use clonesvc::truenas::{TrueNasApi, WsTrueNas};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

type AppState = Arc<RwLock<Config>>;

/// Shared runtime status, updated by the scheduler and read by /api/status.
#[derive(Default, Clone, serde::Serialize)]
struct RunStatus {
    last_cycle: Option<CycleInfo>,
    last_error: Option<String>,
    pcs: Vec<PcStatus>,
    /// All computers discovered on TrueNAS (targets + initiators), for the
    /// settings checkbox list. Sorted, de-duplicated.
    available_pcs: Vec<String>,
    /// Epoch seconds of the next scheduled cycle (for the dashboard countdown).
    next_update_at: Option<u64>,
}

#[derive(Clone, serde::Serialize)]
struct CycleInfo {
    snapshot: String,
    cloned_pcs: usize,
    at: u64,
}

#[derive(Clone, serde::Serialize)]
struct PcStatus {
    name: String,
    version: Option<String>,
    /// Epoch seconds the current clone ZVOL was created (dashboard).
    created_at: Option<u64>,
    /// Leaf of the rollback point (previous clone), when one exists.
    rollback: Option<String>,
    /// ClubFoundry-style state chip: in_sync | waiting | verifying | error |
    /// offline | unmanaged.
    state: String,
    /// Latest available clone version, for the "→ vN" hint and in_sync check.
    latest: Option<String>,
}

type StatusState = Arc<RwLock<RunStatus>>;

/// Per-PC switch states, persisted across restarts. Online PCs whose extent
/// switch is postponed until reconnect.
type DeferredState = Arc<RwLock<std::collections::HashMap<String, PcSwitchState>>>;

/// Shared state for the web handlers: config, runtime status, config file path.
#[derive(Clone)]
struct WebState {
    config: AppState,
    status: StatusState,
    config_path: PathBuf,
    /// Wakes the scheduler to run a cycle immediately (manual create).
    notify: Arc<tokio::sync::Notify>,
    /// Per-PC switch states, for the manual rollback endpoint.
    deferred: DeferredState,
    /// Cached TrueNAS server clock: (epoch_secs, fetched_at). The dashboard's
    /// relative times are computed against this so they follow the TrueNAS
    /// server clock, not the local container clock.
    server_clock: Arc<tokio::sync::Mutex<(u64, std::time::Instant)>>,
    /// Manual selection for a one-off recreate of the chosen PCs.
    manual: Arc<tokio::sync::Mutex<Vec<String>>>,
}

fn state_path() -> PathBuf {
    std::env::var("STATE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/state.json".into())
}

/// Request file the updater sidecar watches (shared volume): a manual update
/// request from the web UI. The sidecar pulls and recreates the container.
fn update_request_path() -> PathBuf {
    std::env::var("UPDATE_REQUEST_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/update_request.json".into())
}

fn read_version(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["version"].as_u64())
        .unwrap_or(0)
}

fn write_version(path: &Path, version: u64) {
    let data = serde_json::json!({ "version": version }).to_string();
    if let Err(e) = clonesvc::engine::write_atomic(path, &data) {
        tracing::warn!("write version failed: {e}");
    }
}

/// Current resident set size in KB, read from /proc/self/status (Linux container).
fn read_rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// Rebuild per-PC status rows from the LIVE TrueNAS targets: the clone each PC
/// currently sees (extent leaf), its creation time, and its rollback point.
/// Re-run after a cycle and after monitor switches so the table never lags the
/// real extents by a full schedule interval.
async fn build_pc_rows(
    api: &WsTrueNas,
    source: &str,
    deferred: &DeferredState,
    online: &std::collections::HashSet<String>,
    managed: &[String],
) -> Vec<PcStatus> {
    let all = discover_targets(api).await;
    // Latest available clone version (max over cln-*), for the in_sync/waiting
    // distinction and the "→ vN" hint.
    let clones = api.dataset_list("Games/cln-").await;
    let mut latest_v: Option<u64> = None;
    for c in &clones {
        if let Some(v) = c.rsplit('-').next().and_then(|s| s.parse::<u64>().ok()) {
            if latest_v.map_or(true, |m| v > m) {
                latest_v = Some(v);
            }
        }
    }
    let latest = latest_v.map(|v| v.to_string());
    // Snapshot rollback + switch states under a brief read lock, then release
    // before the network calls so a held write lock elsewhere cannot deadlock.
    let (rollback, swmap): (
        std::collections::HashMap<String, String>,
        std::collections::HashMap<String, PcSwitchState>,
    ) = {
        let d = deferred.read().await;
        let mut rb = std::collections::HashMap::new();
        let mut sw = std::collections::HashMap::new();
        for (k, s) in d.iter() {
            if let Some(p) = s.prev_extent_path.as_ref() {
                rb.insert(k.clone(), p.rsplit('/').next().unwrap_or("").to_string());
            }
            sw.insert(k.clone(), s.clone());
        }
        (rb, sw)
    };
    let now = now_secs();
    let mut out = Vec::new();
    for t in all
        .iter()
        .filter(|t| !t.extent_disk.trim_start_matches("zvol/").eq_ignore_ascii_case(source))
    {
        let ds = t.extent_disk.trim_start_matches("zvol/").to_string();
        let leaf = ds.rsplit('/').next().unwrap_or("").to_string();
        let cur_ver: Option<u64> = leaf.rsplit('-').next().and_then(|s| s.parse::<u64>().ok());
        let created = api.dataset_created_at(&ds).await;
        let is_online = online.iter().any(|o| o.eq_ignore_ascii_case(&t.name));
        let is_managed = managed.is_empty() || managed.iter().any(|m| m.eq_ignore_ascii_case(&t.name));
        let sw = swmap
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&t.name))
            .map(|(_, s)| s);
        let error = sw.map(|s| s.breaker_open_until > now).unwrap_or(false);
        // ClubFoundry-style state: unmanaged > offline > error > verifying >
        // waiting (older clone, newer exists) > in_sync.
        let state = if !is_managed {
            "unmanaged"
        } else if !is_online {
            "offline"
        } else if error {
            "error"
        } else if sw.map(|s| s.status == "switched").unwrap_or(false) {
            "verifying"
        } else if cur_ver.map_or(false, |cv| latest_v.map_or(false, |lv| cv < lv)) {
            "waiting"
        } else {
            "in_sync"
        };
        out.push(PcStatus {
            name: t.name.clone(),
            version: Some(leaf),
            created_at: created,
            rollback: rollback.get(&t.name).cloned(),
            state: state.to_string(),
            latest: latest.clone(),
        });
    }
    out
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let config_path = std::env::var("CONFIG_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/config.json".into());

    let cfg = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("config load failed: {e}; using defaults");
            Config::default()
        }
    };
    let port = cfg.port;
    let state: AppState = Arc::new(RwLock::new(cfg.clone()));
    let status: StatusState = Arc::new(RwLock::new(RunStatus::default()));
    let notify: Arc<tokio::sync::Notify> = Arc::new(tokio::sync::Notify::new());
    // Manual selection: PCs chosen in the table for a one-off recreate. Empty =
    // the scheduled cycle manages all PCs. Taken (cleared) by the scheduler on
    // the iteration it serves, so it never limits the schedule.
    let manual: Arc<tokio::sync::Mutex<Vec<String>>> = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    // Цикл-планировщик: по интервалу — снапшот мастера, клон + iSCSI-цепочка на
    // каждый ПК, очистка старых снапшотов по использованию. Идемпотентен.
    // Ошибки (TrueNAS недоступен) логируются, службу не роняют.
    let st = state.clone();
    let st_status = status.clone();
    let st_notify = notify.clone();
    let st_manual = manual.clone();
    let deferred: DeferredState = Arc::new(RwLock::new(load_switch_state(&switch_state_path())));
    let st_deferred = deferred.clone();
    let host = cfg.truenas_host.clone();
    let key = cfg.truenas_api_key.clone();
    // After a program update (container restart) do not mint a new clone on
    // startup: the first cycle is skipped, so new versions appear only on the
    // schedule or via manual create. Fresh install (no version file yet) is exempt.
    let mut skip_first_cycle = std::path::Path::new(&state_path()).exists();
    let mut woken = false;

    tokio::spawn(async move {
        let api = WsTrueNas::new(&host, &key);
        let mut pc_states: Vec<PcState> = Vec::new();
        loop {
            let (source, interval, cleanup, managed, cleanup_buffer) = {
                let c = st.read().await;
                (
                    c.source_zvol.clone(),
                    c.interval_minutes,
                    c.cleanup_enabled,
                    c.managed_pcs.clone(),
                    c.cleanup_buffer_minutes,
                )
            };
            // Demo mode (CLONESVC_DEMO=1): seed realistic sample state so the
            // dashboard has data without a reachable TrueNAS. Preview only —
            // bypasses discovery, gating and the cycle.
            if std::env::var("CLONESVC_DEMO").map(|v| v == "1").unwrap_or(false) {
                const DEMO_PCS: [&str; 17] = [
                    "b2x1", "b2x2", "b2x3", "b2x5", "b2x6", "b2x9", "b2x10", "b2x11", "b2x14",
                    "b2x16", "b2x17", "b2x18", "b2x20", "b2x21", "b2x22", "b2x23", "b2x26",
                ];
                let now = now_secs();
                let mut pcs_vec = Vec::new();
                let mut available = Vec::new();
                for (i, name) in DEMO_PCS.iter().enumerate() {
                    let ver = 7 + (i % 3);
                    let created = now.saturating_sub(1800 + 2400 * i as u64);
                    let leaf = format!("cln-{}-{}", name.to_lowercase(), ver);
                    pcs_vec.push(PcStatus {
                        name: name.to_string(),
                        version: Some(leaf),
                        created_at: Some(created),
                        rollback: if i % 4 == 0 {
                            Some(format!("cln-{}-{}", name.to_lowercase(), ver - 1))
                        } else {
                            None
                        },
                        // demo mix so the status chips are visible
                        state: if ver < 9 { "waiting".to_string() } else { "in_sync".to_string() },
                        latest: Some("9".to_string()),
                    });
                    available.push(name.to_string());
                }
                let mut s = st_status.write().await;
                s.pcs = pcs_vec;
                s.available_pcs = available;
                s.next_update_at = Some(now + 2 * 3600);
                s.last_cycle = Some(CycleInfo {
                    snapshot: "snp-9".to_string(),
                    cloned_pcs: DEMO_PCS.len(),
                    at: now.saturating_sub(3600),
                });
                s.last_error = None;
                let notified = st_notify.notified();
                tokio::pin!(notified);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                    _ = &mut notified => {}
                }
                continue;
            }
            // Manual selection for this iteration (taken and cleared so it never
            // limits the schedule): when non-empty, only those PCs are managed
            // this cycle; otherwise the schedule manages all (managed_pcs).
            let manual_now: Vec<String> = {
                let mut m = st_manual.lock().await;
                std::mem::take(&mut *m)
            };
            // a PC is managed when managed_pcs is empty (all) or lists it; a
            // manual selection overrides the list for this cycle only.
            let is_managed = |name: &str| {
                if !manual_now.is_empty() {
                    return manual_now.iter().any(|m| m.eq_ignore_ascii_case(name));
                }
                managed.is_empty() || managed.iter().any(|m| m.eq_ignore_ascii_case(name))
            };
            let all_targets = discover_targets(&api).await;
            let raw_pcs = discover_pcs(&api).await;
            // all discovered computers (targets + initiators) for the settings checkbox list.
            let mut available: Vec<String> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for t in &all_targets {
                // the master target is not a PC: hide it from the manual-create list
                let disk = t.extent_disk.trim_start_matches("zvol/");
                if disk.eq_ignore_ascii_case(&source) {
                    continue;
                }
                if seen.insert(t.name.to_lowercase()) {
                    available.push(t.name.clone());
                }
            }
            // master target names: their initiator groups carry the same name,
            // so drop those initiators from the manual-create list as well.
            let master_names: Vec<String> = all_targets
                .iter()
                .filter(|t| t.extent_disk.trim_start_matches("zvol/").eq_ignore_ascii_case(&source))
                .map(|t| t.name.clone())
                .collect();
            for p in &raw_pcs {
                if master_names.iter().any(|m| m.eq_ignore_ascii_case(p)) {
                    continue;
                }
                if seen.insert(p.to_lowercase()) {
                    available.push(p.clone());
                }
            }
            available.sort();
            {
                // PC×LUN table from the live targets with ClubFoundry-style
                // status chips. Online proxy here: active iSCSI sessions.
                let online_set: std::collections::HashSet<String> = api
                    .iscsi_session_ips()
                    .await
                    .into_iter()
                    .map(|(n, _)| n.to_lowercase())
                    .collect();
                let pcs_vec =
                    build_pc_rows(&api, &source, &st_deferred, &online_set, &managed).await;
                let mut s = st_status.write().await;
                s.available_pcs = available;
                s.pcs = pcs_vec;
            }
            // Active-PC detection: only create clones for PCs that
            // have an iSCSI session now or have EVER had one. A spare machine with
            // a target but no initiator login (never connects) is inactive: no
            // clone is minted and its orphaned clones are purged.
            let session_names: std::collections::HashSet<String> = api
                .iscsi_session_ips()
                .await
                .into_iter()
                .map(|(n, _)| n.to_lowercase())
                .collect();
            let seen_path = seen_pcs_path();
            let mut seen = load_seen_pcs(&seen_path);
            for n in &session_names {
                seen.insert(n.clone());
            }
            save_seen_pcs(&seen_path, &seen);
            // an initiator group is the admin's intent: a PC with a group is
            // maintained even before its first iSCSI session (onboarding), so
            // new PCs get their target+clone without a chicken-and-egg login.
            let group_names: std::collections::HashSet<String> =
                raw_pcs.iter().map(|p| p.to_lowercase()).collect();
            let is_active = |name: &str| {
                let l = name.to_lowercase();
                session_names.contains(&l) || seen.contains(&l) || group_names.contains(&l)
            };

            let targets: Vec<_> = all_targets
                .iter()
                .filter(|t| {
                    // skip the master target: its extent points directly at the source zvol
                    // (a clone target's extent points at a cln-* / *_Clone instead).
                    // Any managed target is maintained: a manually added target is
                    // onboarded without waiting for a session or an initiator group.
                    let disk = t.extent_disk.trim_start_matches("zvol/");
                    !disk.eq_ignore_ascii_case(&source) && is_managed(&t.name)
                })
                .cloned()
                .collect();
            let pcs: Vec<String> = raw_pcs
                .into_iter()
                .filter(|p| is_managed(p) && is_active(p))
                .collect();

            // Rollback points (previous clones) are kept out of cleanup so a
            // post-verify rollback stays possible.
            let keep_paths: std::collections::HashSet<String> = {
                let d = st_deferred.read().await;
                d.values()
                    .filter_map(|s| s.prev_extent_path.clone())
                    .map(|p| p.trim_start_matches("zvol/").to_string())
                    .collect()
            };
            // Tracked clones: cleanup and purge only touch service-created
            // clones; seed with the ones currently referenced so legacy in-use
            // clones become deletable once orphaned later.
            let mut managed_clones = load_managed_clones(&managed_clones_path());
            for t in &all_targets {
                let ds = t.extent_disk.trim_start_matches("zvol/");
                if !ds.eq_ignore_ascii_case(&source) {
                    managed_clones.insert(ds.to_string());
                }
            }
            save_managed_clones(&managed_clones_path(), &managed_clones);
            // Stage 5: management safety — persist the confirmed flag for managed
            // PCs; the destructive purge below acts only on confirmed PCs.
            let confirmed_pcs: std::collections::HashSet<String> = {
                let mut d = st_deferred.write().await;
                let mut set = std::collections::HashSet::new();
                for t in &all_targets {
                    let disk = t.extent_disk.trim_start_matches("zvol/");
                    if disk.eq_ignore_ascii_case(&source) || !is_managed(&t.name) {
                        continue;
                    }
                    match d.iter().find(|(k, _)| k.eq_ignore_ascii_case(&t.name)).map(|(k, _)| k.clone()) {
                        Some(k) => {
                            d.get_mut(&k).unwrap().confirmed = true;
                        }
                        None => {
                            d.insert(t.name.clone(), PcSwitchState { confirmed: true, ..Default::default() });
                        }
                    }
                    set.insert(t.name.to_lowercase());
                }
                save_switch_state(&switch_state_path(), &d);
                set
            };
            // Purge clones of managed-but-inactive PCs (never connect).
            for t in &all_targets {
                let disk = t.extent_disk.trim_start_matches("zvol/");
                if !disk.eq_ignore_ascii_case(&source)
                    && is_managed(&t.name)
                    && !is_active(&t.name)
                    && confirmed_pcs.contains(&t.name.to_lowercase())
                {
                    // grace: a never-connected target keeps its clone for 24h, so
                    // a manually onboarded PC that connects later is not left on a
                    // deleted disk; older inactivity means a spare machine.
                    let spare = match api.dataset_created_at(&disk).await {
                        Some(c) => now_secs().saturating_sub(c) > 24 * 3600,
                        None => false,
                    };
                    if !spare {
                        continue;
                    }
                    let del = purge_inactive_clones(&api, &t.name, &managed_clones).await;
                    if !del.is_empty() {
                        info!("purged {} clone(s) for inactive {}", del.len(), t.name);
                        clonesvc::history::record(
                            &clonesvc::history::history_path(),
                            "purge",
                            Some(&t.name),
                            &format!("purged {} clone(s) for inactive PC", del.len()),
                        );
                    }
                }
            }
            // Drop inactive PCs from the switch store so the monitor stops
            // tracking (and pinging) machines that never connect. This walks the
            // STORE (not the targets) so a PC whose target was removed is still
            // dropped: any store entry with no session and never seen is inactive.
            {
                let keys: Vec<String> = st_deferred.read().await.keys().cloned().collect();
                let dead: Vec<String> = keys.iter().filter(|k| !is_active(k)).cloned().collect();
                if !dead.is_empty() {
                    let mut d = st_deferred.write().await;
                    for name in &dead {
                        d.remove(name);
                    }
                    save_switch_state(&switch_state_path(), &d);
                    info!("dropped inactive PCs from switch store: {}", dead.join(", "));
                }
            }
            if targets.is_empty() && pcs.is_empty() {
                tracing::warn!("no iSCSI targets and no initiators; skipping cycle");
                let notified = st_notify.notified();
                tokio::pin!(notified);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)) => {}
                    _ = &mut notified => { woken = true; }
                }
                continue;
            }
            // Program-update guard: the first cycle after a restart mints no
            // new clone; updates happen on schedule or manually instead.
            if skip_first_cycle {
                skip_first_cycle = false;
                info!("restart: skipping first cycle (no new clones on startup)");
                let notified = st_notify.notified();
                tokio::pin!(notified);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)) => {}
                    _ = &mut notified => { woken = true; }
                }
                continue;
            }
            // Source-change gate (ClubFoundry-style signal): changed = the last
            // snapshot pins diverged blocks (snapshot used > 0) or the live zvol
            // referenced moved since the snapshot. Missing live referenced (API
            // hiccup) skips instead of minting a spurious version; missing
            // snapshot info means bootstrap and proceeds. A manual create
            // forces the cycle through.
            let live_ref = api.dataset_referenced(&source).await;
            let last_ver = read_version(&state_path());
            let snap_props = if last_ver == 0 {
                None
            } else {
                api.snapshot_props(&source, &format!("snp-{last_ver}")).await
            };
            let manual_wake = woken || !manual_now.is_empty();
            woken = false;
            if clonesvc::engine::gate_skip(live_ref, snap_props, manual_wake) {
                info!("source-change gate: skipping cycle (master unchanged or signal unavailable)");
                // Cleanup still runs on gated cycles: PCs that rebooted since
                // the last cycle switched to newer clones between cycles, so
                // the old clones and their snapshots are orphaned now.
                if cleanup {
                    let keep = read_version(&state_path()).to_string();
                    match cleanup_unused_clones(&api, "Games/cln-", &keep, cleanup_buffer, &managed_clones, &keep_paths).await {
                        Ok(del) => info!("cleanup clones: deleted {} unused", del.len()),
                        Err(e) => tracing::warn!("cleanup clones failed: {e}"),
                    }
                    let mut gstates: Vec<PcState> = Vec::new();
                    for t in &all_targets {
                        let ds = t.extent_disk.trim_start_matches("zvol/");
                        if ds.eq_ignore_ascii_case(&source) {
                            continue;
                        }
                        if let Some(ver) = ds.rsplit('-').next().filter(|v| !v.is_empty()) {
                            gstates.push(PcState { name: t.name.clone(), current_version: Some(format!("snp-{ver}")) });
                        }
                    }
                    match cleanup_unused(&api, &source, &gstates).await {
                        Ok(del) => info!("cleanup snapshots: deleted {} old", del.len()),
                        Err(e) => tracing::warn!("cleanup snapshots failed: {e}"),
                    }
                }
                let notified = st_notify.notified();
                tokio::pin!(notified);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)) => {}
                    _ = &mut notified => { woken = true; }
                }
                continue;
            }

            // Capacity pre-check: a thin clone grows from writes, not a full
            // copy, so skip only when the pool is nearly full (<10% free).
            let pool_name = source.split('/').next().unwrap_or("").to_string();
            if let Some((free, size)) = api.pool_space(&pool_name).await {
                if size > 0 && free.saturating_mul(10) < size {
                    tracing::warn!("pool {pool_name}: free {free} of {size} (<10%); skipping cycle");
                    let mut s = st_status.write().await;
                    s.last_error = Some(format!("pool {}: free {} of {}", pool_name, free, size));
                    drop(s);
                    let notified = st_notify.notified();
                    tokio::pin!(notified);
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)) => {}
                        _ = &mut notified => { woken = true; }
                    }
                    continue;
                }
            }

            let sp = state_path();
            let version = read_version(&sp) + 1;
            let snap_name = format!("snp-{version}");
            let snap_id = format!("{source}@{snap_name}");

            // ensure master snapshot exists (idempotent)
            let existing_snaps = api.snapshot_list(&source).await;
            if !existing_snaps.iter().any(|s| s.name == snap_name) {
                if let Err(e) = api.snapshot_create(&source, &snap_name).await {
                    tracing::warn!("snapshot_create failed: {e}");
                }
            }

            // auto-create missing iSCSI targets for PCs that have none
            // (check against ALL targets incl. master, so the master isn't duplicated)
            let existing_names: Vec<String> = all_targets.iter().map(|t| t.name.clone()).collect();
            match ensure_targets(&api, &source, &pcs, &existing_names, &snap_id).await {
                Ok(created) => {
                    if !created.is_empty() {
                        info!("ensure_targets created: {}", created.join(", "));
                    }
                }
                Err(e) => tracing::warn!("ensure_targets: {e}"),
            }

            // run cycle on all targets (re-discover to include newly created),
            // applying the same master/managed filter so the master is not cloned.
            let targets: Vec<_> = discover_targets(&api)
                .await
                .into_iter()
                .filter(|t| {
                    let disk = t.extent_disk.trim_start_matches("zvol/");
                    !disk.eq_ignore_ascii_case(&source) && is_managed(&t.name)
                })
                .collect();
            // Stage 2: skip PCs whose circuit breaker is open (persistently
            // failing), so a bad PC does not spin the cycle every run.
            let targets: Vec<_> = {
                let d = st_deferred.read().await;
                clonesvc::engine::filter_breaker_open(&targets, &d, now_secs())
            };
            // Liveness via ICMP ping, not the iSCSI session: SCST keeps a dead
            // session open through a reboot, so
            // session presence cannot tell an online PC from a rebooting one.
            let target_names: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
            let online = online_via_ping(&api, &target_names, &pc_ips_path()).await;
            match run_cycle_online(&api, &source, &targets, &snap_name, &online).await {
                Ok(updates) => {
                    let switched = updates.iter().filter(|(_, s)| s.status == "switched").count();
                    let deferred = updates.iter().filter(|(_, s)| s.status == "deferred").count();
                    info!(
                        "cycle ok: snapshot={} switched={} deferred={}",
                        snap_name, switched, deferred
                    );
                    clonesvc::history::record(
                        &clonesvc::history::history_path(),
                        "cycle",
                        None,
                        &format!("snapshot {} switched={} deferred={}", snap_name, switched, deferred),
                    );
                    write_version(&sp, version);

                    // Stage 2: merge cycle results into the persistent store,
                    // preserving breaker/confirmed state, and record per-PC
                    // success/failure for the circuit breaker.
                    let mut d = st_deferred.write().await;
                    let tripped =
                        clonesvc::engine::merge_cycle_results(&mut d, &targets, updates, now_secs());
                    if !tripped.is_empty() {
                        info!("breaker tripped for: {}", tripped.join(", "));
                        clonesvc::history::record(
                            &clonesvc::history::history_path(),
                            "breaker",
                            None,
                            &format!("breaker opened for {}", tripped.join(", ")),
                        );
                    }
                    save_switch_state(&switch_state_path(), &d);
                    drop(d);
                    pc_states.clear();
                    for t in &targets {
                        pc_states.push(PcState { name: t.name.clone(), current_version: Some(snap_name.clone()) });
                    }
                    // publish runtime status for /api/status: re-read the LIVE
                    // extents after the cycle so the table reflects the clones PCs
                    // just switched to, not the pre-cycle snapshot.
                    let online_set: std::collections::HashSet<String> =
                        online.iter().map(|o| o.to_lowercase()).collect();
                    let pcs_vec =
                        build_pc_rows(&api, &source, &st_deferred, &online_set, &managed).await;
                    {
                        let mut s = st_status.write().await;
                        s.last_cycle = Some(CycleInfo {
                            snapshot: snap_name.clone(),
                            cloned_pcs: switched + deferred,
                            at: now_secs(),
                        });
                        s.last_error = None;
                        s.pcs = pcs_vec;
                        // the countdown is anchored to the last real cycle:
                        // clone creation time + interval, not to every loop pass
                        s.next_update_at = Some(now_secs() + u64::from(interval.max(1)) * 60);
                    }
                    if cleanup {
                        // Stage 4: receipt of the current structure before cleanup.
                        clonesvc::engine::record_receipt(&api, &source, &clonesvc::engine::receipt_path()).await;
                        // clones first: a snapshot can only be deleted after its
                        // dependent clones are gone.
                        match cleanup_unused_clones(&api, "Games/cln-", &version.to_string(), cleanup_buffer, &managed_clones, &keep_paths).await {
                            Ok(del) => info!("cleanup clones: deleted {} unused", del.len()),
                            Err(e) => tracing::warn!("cleanup clones failed: {e}"),
                        }
                        match cleanup_unused(&api, &source, &pc_states).await {
                            Ok(del) => info!("cleanup snapshots: deleted {} old", del.len()),
                            Err(e) => tracing::warn!("cleanup snapshots failed: {e}"),
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("cycle failed (TrueNAS недоступен?): {e}");
                    let mut s = st_status.write().await;
                    s.last_error = Some(e);
                }
            }
            // Stage 3: reconciliation — heal targets whose extent points at a
            // missing clone (deleted out-of-band). Capped per pass.
            {
                let healed = clonesvc::engine::reconcile(&api, &source, &targets, &snap_name, 5).await;
                if !healed.is_empty() {
                    info!("reconciled {} PC(s): {}", healed.len(), healed.join(", "));
                }
            }
            let notified = st_notify.notified();
            tokio::pin!(notified);
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)) => {}
                _ = &mut notified => {}
            }
        }
    });

    // Monitor: adaptive ICMP liveness. A continuous ping loop
    // over the tracked PCs: normal cadence 3s, dropping to 100ms the moment a PC
    // shows its first failed ping; after 5 consecutive failures (~500ms of loss)
    // the PC is confirmed down and its deferred switch fires. The iSCSI session
    // is not used: SCST keeps a dead session open through a reboot.
    let mon_host = cfg.truenas_host.clone();
    let mon_key = cfg.truenas_api_key.clone();
    let mon_deferred = deferred.clone();
    let st_mon = state.clone();
    let st_status_mon = status.clone();
    tokio::spawn(async move {
        let api = WsTrueNas::new(&mon_host, &mon_key);
        let sp = switch_state_path();
        let ip_path = pc_ips_path();
        let mut ping_states: std::collections::HashMap<String, PingState> = std::collections::HashMap::new();
        info!("switch monitor started");
        loop {
            let snapshot: std::collections::HashMap<String, PcSwitchState> = mon_deferred.read().await.clone();
            if !snapshot.is_empty() {
                let pcs: Vec<String> = snapshot.keys().cloned().collect();
                let rapid = ping_states.values().any(|s| s.rapid);
                let mut ips = load_pc_ips(&ip_path);
                // Harvest IPs from active sessions only at the normal cadence;
                // rapid ticks (a PC down for hours) just keep pinging.
                if !rapid {
                    for (name, ip) in api.iscsi_session_ips().await {
                        if !ip.is_empty() {
                            ips.insert(name.to_lowercase(), ip);
                        }
                    }
                    save_pc_ips(&ip_path, &ips);
                }
                // Adaptive liveness: confirmed-down PCs (fail threshold reached).
                let down = ping_cycle(&pcs, &ips, &mut ping_states).await;
                let online: Vec<String> = pcs
                    .iter()
                    .filter(|p| !down.iter().any(|d| d.eq_ignore_ascii_case(p)))
                    .cloned()
                    .collect();
                info!(
                    "monitor tick: online=[{}] deferred={} offline=[{}]",
                    online.join(","),
                    snapshot.len(),
                    down.join(",")
                );
                // In rapid mode act only on events: switches fire when a PC is
                // confirmed down; plain rapid ticks skip the heavy work.
                if !down.is_empty() || !rapid {
                    let buffer = st_mon.read().await.cleanup_buffer_minutes;
                    let targets = discover_targets(&api).await;
                    let tracked: std::collections::HashSet<String> = snapshot.keys().cloned().collect();
                    let mut store = snapshot;
                    let changed = manage_switches(&api, &mut store, &online, &targets, now_secs(), buffer).await;
                    if !changed.is_empty() {
                        let mut d = mon_deferred.write().await;
                        *d = store;
                        save_switch_state(&sp, &d);
                        info!("monitor: applied switches/verify/rollback for {}", changed.join(", "));
                        drop(d);
                        // refresh the table so switched/verified PCs show their
                        // new extents immediately instead of lagging a cycle.
                        // Build rows first (no status lock), then publish under a
                        // brief write lock.
                        let (source, managed) = {
                            let c = st_mon.read().await;
                            (c.source_zvol.clone(), c.managed_pcs.clone())
                        };
                        let online_set: std::collections::HashSet<String> =
                            online.iter().map(|o| o.to_lowercase()).collect();
                        let rows =
                            build_pc_rows(&api, &source, &mon_deferred, &online_set, &managed).await;
                        let mut s = st_status_mon.write().await;
                        s.pcs = rows;
                    }
                    // Stop tracking PCs that are no longer managed.
                    ping_states.retain(|k, _| tracked.contains(k));
                }
            }
            // Adaptive cadence: rapid while any PC is in rapid mode, else normal.
            let delay = next_delay_ms(&ping_states);
            tokio::select! {
                _ = api.wait_event() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {}
            }
        }
    });

    let web = WebState {
        config: state.clone(),
        status: status.clone(),
        config_path: config_path.clone(),
        notify: notify.clone(),
        deferred: deferred.clone(),
        server_clock: Arc::new(tokio::sync::Mutex::new((
            0,
            std::time::Instant::now() - std::time::Duration::from_secs(60),
        ))),
        manual: manual.clone(),
    };
    let app = Router::new()
        .route("/", get(dashboard))
        .route("/health", get(health))
        .route("/api/config", get(get_config).post(post_config))
        .route("/api/status", get(get_status))
        .route("/api/history", get(get_history))
        .route("/api/tasks", get(get_tasks))
        .route("/api/create", post(post_create))
        .route("/api/updates/check", get(updates_check))
        .route("/api/updates/apply", post(updates_apply))
        .route("/api/rollback", post(post_rollback))
        .with_state(web);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    info!("listening on {addr}");
    axum::serve(listener, app).await.unwrap();
}

async fn dashboard() -> Html<&'static str> {
    Html(r#"<!doctype html><html lang="ru" data-theme="light"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Clone Service</title>
<link rel="preconnect" href="https://rsms.me/">
<link rel="stylesheet" href="https://rsms.me/inter/inter.css">
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;600&display=swap">
<style>
:root{--bg:#F4F6F8;--card:#FFF;--card2:#F7F9FB;--text:#16202B;--muted:#5C6B7A;--border:#DCE2E8;--accent:#0E7C66;--accent-text:#FFF;--ok:#178A5B;--warn:#B7791F;--err:#C0392B;--shadow:0 1px 2px rgba(16,24,32,.06),0 4px 12px rgba(16,24,32,.05);--font:'Inter',-apple-system,BlinkMacSystemFont,system-ui,sans-serif;--mono:'JetBrains Mono',ui-monospace,SFMono-Regular,Menlo,monospace;--radius:10px;--status-healthy:#15803d;--status-attention:#b45309;--status-warning:#c2410c;--status-error:#b91c1c;--status-neutral:#6b7280}
[data-theme=dark]{--bg:#0E1216;--card:#161C23;--card2:#1B232C;--text:#E7ECF2;--muted:#93A0AE;--border:#2A343F;--accent:#2DD4BF;--accent-text:#06241F;--ok:#34D399;--warn:#FBBF24;--err:#F87171;--shadow:0 1px 2px rgba(0,0,0,.3),0 6px 16px rgba(0,0,0,.25);--status-healthy:#16a34a;--status-attention:#ca8a04;--status-warning:#ea580c;--status-error:#dc2626;--status-neutral:#71717a}
*{box-sizing:border-box;margin:0;padding:0}
body{font-family:var(--font);background:var(--bg);color:var(--text);line-height:1.55;-webkit-font-smoothing:antialiased}
header{position:sticky;top:0;z-index:10;display:flex;align-items:center;justify-content:space-between;padding:12px 20px;background:color-mix(in srgb,var(--bg) 88%,transparent);backdrop-filter:saturate(140%) blur(8px);border-bottom:1px solid var(--border)}
.brand{font-weight:600;font-size:15px;letter-spacing:-.01em}
.ver{font-family:var(--mono);font-size:11px;color:var(--muted);margin-left:8px}
.icon-btn{width:34px;height:34px;display:inline-flex;align-items:center;justify-content:center;border:1px solid var(--border);border-radius:8px;background:var(--card2);color:var(--text);cursor:pointer}
.icon-btn:hover{border-color:var(--accent)}
.icon-btn:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
main{max-width:1080px;margin:0 auto;padding:20px}
.card{background:var(--card);border:1px solid var(--border);border-radius:var(--radius);box-shadow:var(--shadow);padding:18px;margin-bottom:16px}
h2{font-size:14px;font-weight:600;margin-bottom:12px}
.hero{display:flex;align-items:center;gap:32px;flex-wrap:wrap;padding:24px}
.hero-time{display:flex;flex-direction:column}
.clock{font-family:var(--mono);font-size:44px;font-weight:600;letter-spacing:-.02em;font-variant-numeric:tabular-nums;line-height:1}
.clock-label{font-size:12px;color:var(--muted);margin-top:6px}
.hero-count{display:flex;flex-direction:column;margin-left:auto;text-align:right}
.count-label{font-size:12px;color:var(--muted);margin-bottom:6px}
.count{font-family:var(--mono);font-size:26px;font-weight:600;font-variant-numeric:tabular-nums}
.count.ok{color:var(--ok)}.count.warn{color:var(--warn)}.count.err{color:var(--err)}
.hero-meta{width:100%;font-size:13px;color:var(--muted);border-top:1px solid var(--border);padding-top:12px;margin-top:4px}
.err{color:var(--err)}
table{width:100%;border-collapse:collapse;font-size:13px}
th{text-align:left;font-weight:600;color:var(--muted);font-size:12px;padding:8px 10px;border-bottom:1px solid var(--border)}
td{padding:9px 10px;border-bottom:1px solid var(--border);font-variant-numeric:tabular-nums}
.mono{font-family:var(--mono)}
.cb{width:34px;text-align:center}
input[type=checkbox]{width:15px;height:15px;accent-color:var(--accent);cursor:pointer}
tr.selected{background:color-mix(in srgb,var(--accent) 9%,transparent)}
.chip{display:inline-flex;align-items:center;gap:6px;font-size:12px;color:var(--text)}
.dot{width:8px;height:8px;border-radius:50%;flex:none}
.dot.healthy{background:var(--status-healthy)}
.dot.attention{background:var(--status-attention)}
.dot.error{background:var(--status-error)}
.dot.neutral{background:var(--status-neutral)}
.toolbar{display:flex;align-items:center;gap:10px;margin-bottom:12px;flex-wrap:wrap}
.btn{display:inline-flex;align-items:center;gap:6px;padding:7px 14px;border-radius:8px;border:1px solid var(--border);background:var(--card2);color:var(--text);font-size:13px;font-weight:500;cursor:pointer;transition:background .12s,border-color .12s}
.btn:hover{border-color:var(--accent)}
.btn:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
.btn-primary{background:var(--accent);color:var(--accent-text);border-color:var(--accent)}
.btn-primary:hover{filter:brightness(1.08)}
label{display:block;font-size:13px;margin-bottom:4px;color:var(--muted)}
input[type=number],input[type=text]{font:inherit;padding:7px 10px;border:1px solid var(--border);border-radius:8px;background:var(--card2);color:var(--text);width:100%}
input:focus-visible{outline:2px solid var(--accent);outline-offset:1px}
.field{margin-bottom:12px}
.check{display:flex;align-items:center;gap:8px;margin-bottom:8px;font-size:13px}
.check input{width:auto}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(280px,1fr));gap:16px}
.hrow{display:flex;align-items:flex-end;gap:12px;flex-wrap:wrap}
.hfield{display:flex;flex-direction:column}
.hfield label{font-size:12px;margin-bottom:4px}
.hfield input{width:150px}
.hrow .check{margin-bottom:0;align-self:flex-end}
details.card{padding:0}
details summary{cursor:pointer;padding:16px 18px;font-weight:600;font-size:14px;list-style:none}
details summary::-webkit-details-marker{display:none}
details[open] summary{border-bottom:1px solid var(--border)}
details .body{padding:16px 18px}
.ev{padding:7px 0;border-bottom:1px solid var(--border);font-size:13px}
.ev:last-child{border-bottom:0}
.msg{font-size:12px;color:var(--muted);margin-top:8px}
@media (max-width:720px){.hero{gap:16px}.clock{font-size:34px}.hero-count{margin-left:0;text-align:left}table{font-size:12px}th,td{padding:6px}}
@media (prefers-reduced-motion:reduce){*{animation-duration:.01ms!important;transition-duration:.01ms!important}}
</style></head><body>
<header>
<div class="brand">Clone Service<span class="ver" id="version"></span></div>
<button class="icon-btn" id="theme-toggle" aria-label="Переключить тему" title="Переключить тему">◐</button>
</header>
<main>
<section class="card hero">
<div class="hero-time"><span class="clock" id="clock">--:--:--</span><span class="clock-label">время сервера TrueNAS</span></div>
<div class="hero-count"><span class="count-label">до обновления</span><span class="count" id="countdown">—</span></div>
<div class="hero-meta" id="meta">загрузка…</div>
</section>
<section class="card">
<h2>Настройки и обновление</h2>
<form id="cfg" class="hrow">
<div class="hfield"><label for="f-interval">Интервал, мин</label><input id="f-interval" name="interval_minutes" type="number" min="1"></div>
<div class="hfield"><label for="f-source">Источник (ZVOL)</label><input id="f-source" name="source_zvol" type="text"></div>
<label class="check"><input name="auto_update" type="checkbox"> Автообновление</label>
<button class="btn btn-primary" type="submit">Сохранить</button>
<button class="btn" type="button" id="check-upd">Проверить обновления</button>
<span class="msg" id="save-msg"></span>
<span class="msg" id="upd-msg"></span>
</form>
</section>
<section class="card">
<h2>ПК × LUN</h2>
<div class="toolbar">
<button class="btn" type="button" id="sel-all">Выбрать все</button>
<button class="btn" type="button" id="sel-none">Снять</button>
<button class="btn btn-primary" type="button" id="exec">Обновить выбранные</button>
<span class="msg" id="create-msg"></span>
</div>
<table><thead><tr><th class="cb"><input type="checkbox" id="head-cb" aria-label="Выбрать все строки"></th><th>ПК</th><th>Клон</th><th>Создан</th><th>Статус</th><th></th></tr></thead><tbody id="pcs-body"></tbody></table>
</section>
<details class="card" id="history"><summary>История событий</summary><div class="body" id="history-body">—</div></details>
<details class="card" id="tasks"><summary>Очередь задач</summary><div class="body" id="tasks-body">—</div></details>
</main>
<script>
const $=(s)=>document.querySelector(s);
let interval=360;
const selected=new Set();
function isSel(n){return selected.has(String(n).toLowerCase());}
function setSel(n,v){const k=String(n).toLowerCase();if(v)selected.add(k);else selected.delete(k);}
function pad(n){return n<10?'0'+n:''+n;}
function fmtHMS(ts){const d=new Date(ts*1000);return pad(d.getHours())+':'+pad(d.getMinutes())+':'+pad(d.getSeconds());}
function fmtAgo(ts,now){if(!ts||!now)return '—';const d=now-ts;if(d<0)return '—';if(d<60)return d+' с назад';if(d<3600)return Math.floor(d/60)+' мин назад';if(d<86400)return Math.floor(d/3600)+' ч '+Math.floor((d%3600)/60)+' мин назад';return Math.floor(d/86400)+' дн назад';}
function fmtDur(d){if(d<60)return d+' с';if(d<3600)return Math.floor(d/60)+' мин '+pad(d%60)+' с';if(d<86400)return Math.floor(d/3600)+' ч '+Math.floor((d%3600)/60)+' мин';return Math.floor(d/86400)+' дн '+Math.floor((d%86400)/3600)+' ч';}
function countdown(target,now){if(!target||!now)return{t:'—',c:''};const d=target-now;if(d<=0)return{t:'просрочено на '+fmtDur(-d),c:'err'};if(d<3600)return{t:fmtDur(d),c:'warn'};return{t:fmtDur(d),c:'ok'};}
function syncHead(){
 const cbs=[...document.querySelectorAll('#pcs-body input[type=checkbox]')];
 const all=cbs.length>0&&cbs.every(c=>c.checked);
 const head=$('#head-cb');head.checked=all;head.indeterminate=!all&&cbs.some(c=>c.checked);
}
function chip(p,now){
  const st=p.state;
  if(st==='unmanaged')return{c:'neutral',t:'Не управляется'};
  if(st==='offline')return{c:'neutral',t:'Оффлайн'};
  if(st==='error')return{c:'error',t:'Ошибка'};
  if(st==='verifying')return{c:'attention',t:'Проверка…'};
  if(st==='waiting')return{c:'attention',t:'Ожидает перезагрузки'+(p.latest?' → v'+p.latest:'')};
  const next=p.created_at?p.created_at+interval*60:null;
  const cd=countdown(next,now);
  return{c:'healthy',t:'В синхронизации'+(cd.t&&cd.t!=='—'?' · следующее через '+cd.t:'')};
}
function renderTable(pcs,now){
 const tb=$('#pcs-body');tb.innerHTML='';
 pcs.forEach(p=>{
  const ch=chip(p,now);
  const tr=document.createElement('tr');
  if(isSel(p.name))tr.className='selected';
  tr.innerHTML='<td class="cb"><input type="checkbox" data-pc="'+p.name+'" '+(isSel(p.name)?'checked':'')+' aria-label="Выбрать '+p.name+'"></td>'
   +'<td>'+p.name+'</td><td class="mono">'+(p.version||'—')+'</td><td>'+fmtAgo(p.created_at,now)+'</td>'
   +'<td><span class="chip"><span class="dot '+ch.c+'"></span>'+ch.t+'</span></td>'
   +'<td>'+(p.rollback?'<button class="btn" data-rb="'+p.name+'">Откат</button>':'')+'</td>';
  tb.appendChild(tr);
 });
 syncHead();
}
async function refresh(){
 try{
  const s=await (await fetch('/api/status')).json();
  interval=s.interval_minutes||interval;
  const now=s.now||Math.floor(Date.now()/1000);
  $('#clock').textContent=fmtHMS(now);
  const gc=countdown(s.next_update_at,now);const ce=$('#countdown');ce.textContent=gc.t;ce.className='count '+gc.c;
  let meta='';
  if(s.last_cycle)meta+='Последний цикл: '+s.last_cycle.snapshot+', ПК: '+s.last_cycle.cloned_pcs+', '+fmtAgo(s.last_cycle.at,now);
  else meta+='Цикл ещё не выполнялся';
  if(s.memory_kb)meta+=' · Память: '+(s.memory_kb/1024).toFixed(1)+' МБ';
  if(s.last_error)meta+=' · <span class="err">Ошибка: '+s.last_error+'</span>';
  $('#meta').innerHTML=meta;
  const pcs=(s.pcs||[]).slice().sort((a,b)=>a.name.localeCompare(b.name,undefined,{numeric:true}));
  renderTable(pcs,now);
 }catch(e){$('#meta').innerHTML='<span class="err">'+e+'</span>';}
}
async function loadVersion(){try{const h=await (await fetch('/health')).json();$('#version').textContent='v'+h.version;}catch(e){}}
async function loadCfg(){
 const c=await (await fetch('/api/config')).json();
 $('#f-interval').value=c.interval_minutes;$('#f-source').value=c.source_zvol;
 document.querySelector('[name=auto_update]').checked=!!c.auto_update;
}
$('#cfg').addEventListener('submit',async ev=>{ev.preventDefault();const f=ev.target;
 const body={interval_minutes:+f.interval_minutes.value,source_zvol:f.source_zvol.value,cleanup_enabled:f.cleanup_enabled.checked,auto_update:f.auto_update.checked};
 const r=await fetch('/api/config',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
 $('#save-msg').textContent=r.ok?'сохранено':'ошибка';});
$('#pcs-body').addEventListener('change',ev=>{
 const cb=ev.target.closest('input[type=checkbox]');if(!cb)return;
 setSel(cb.dataset.pc,cb.checked);
 const tr=cb.closest('tr');if(tr)tr.classList.toggle('selected',cb.checked);
 syncHead();});
$('#head-cb').addEventListener('change',ev=>{
 document.querySelectorAll('#pcs-body input[type=checkbox]').forEach(cb=>{cb.checked=ev.target.checked;setSel(cb.dataset.pc,ev.target.checked);});
 document.querySelectorAll('#pcs-body tr').forEach(tr=>tr.classList.toggle('selected',ev.target.checked));});
$('#sel-all').addEventListener('click',()=>{const h=$('#head-cb');h.checked=true;h.dispatchEvent(new Event('change'));});
$('#sel-none').addEventListener('click',()=>{const h=$('#head-cb');h.checked=false;h.dispatchEvent(new Event('change'));});
$('#exec').addEventListener('click',async()=>{
 const msg=$('#create-msg');
 if(!selected.size){msg.textContent='ничего не выбрано';return;}
 const r=await fetch('/api/create',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({pcs:[...selected]})});
 msg.textContent=r.ok?'выполняется…':'ошибка';});
$('#pcs-body').addEventListener('click',async ev=>{const b=ev.target.closest('button[data-rb]');if(!b)return;b.disabled=true;
 await fetch('/api/rollback',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({pc:b.dataset.rb})});await refresh();});
async function checkUpdates(){
 const msg=$('#upd-msg');msg.textContent='проверка…';
 let r;try{r=await (await fetch('/api/updates/check')).json();}catch(e){msg.textContent='ошибка проверки';return;}
 if(r.error){msg.textContent='ошибка: '+r.error;return;}
 msg.textContent='текущая версия '+r.current+', последняя '+r.latest;
 if(!r.available){msg.textContent+=' — обновлений нет';return;}
 if(!confirm('Доступно обновление: '+r.current+' → '+r.latest+'. Обновиться?')){msg.textContent='отменено';return;}
 msg.textContent='обновление…';
 await fetch('/api/updates/apply',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({tag:r.latest})});
 for(let i=0;i<40;i++){await new Promise(res=>setTimeout(res,3000));
  try{const h=await (await fetch('/health')).json();if(h.version!==r.current){msg.textContent='обновлено до '+h.version;loadVersion();refresh();return;}}catch(e){}}
 msg.textContent='обновление не подтвердилось';}
$('#check-upd').addEventListener('click',checkUpdates);
async function loadHistory(){const box=$('#history-body');box.innerHTML='загрузка…';
 try{const h=await (await fetch('/api/history')).json();const ev=(h.events||[]).slice().reverse();
  box.innerHTML=ev.length?ev.map(e=>'<div class="ev"><span class="mono">'+new Date(e.at*1000).toLocaleString('ru-RU')+'</span> <b>'+e.event+'</b>'+(e.pc?' ['+e.pc+']':'')+' — '+e.message+'</div>').join(''):'событий нет';
 }catch(e){box.innerHTML='<span class="err">'+e+'</span>';}}
async function loadTasks(){const box=$('#tasks-body');box.innerHTML='загрузка…';
 try{const t=await (await fetch('/api/tasks')).json();const ts=(t.tasks||[]);
  box.innerHTML=ts.length?ts.map(x=>'<div class="ev"><b>'+x.pc+'</b> · '+x.kind+' · попыток: '+x.attempts+' · '+x.status+'</div>').join(''):'задач нет';
 }catch(e){box.innerHTML='<span class="err">'+e+'</span>';}}
$('#history').addEventListener('toggle',e=>{if(e.target.open)loadHistory();});
$('#tasks').addEventListener('toggle',e=>{if(e.target.open)loadTasks();});
$('#theme-toggle').addEventListener('click',()=>{const html=document.documentElement;
 const cur=html.getAttribute('data-theme')==='dark'?'light':'dark';html.setAttribute('data-theme',cur);
 try{localStorage.setItem('cs-theme',cur);}catch(e){}});
(function(){try{const t=localStorage.getItem('cs-theme');if(t)document.documentElement.setAttribute('data-theme',t);}catch(e){}})();
loadVersion();loadCfg();refresh();setInterval(refresh,5000);
</script>
</body></html>"#)
}

async fn health(State(ws): State<WebState>) -> impl IntoResponse {
    let c = ws.config.read().await;
    Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "status": "ok",
        "source_zvol": c.source_zvol,
        "interval_minutes": c.interval_minutes,
        "pcs": c.managed_pcs.len()
    }))
}

async fn get_config(State(ws): State<WebState>) -> Json<Config> {
    let mut c = ws.config.read().await.clone();
    if !c.truenas_api_key.is_empty() {
        c.truenas_api_key = "********".to_string();
    }
    Json(c)
}

/// Apply a partial config update from the web UI: merge the provided fields into
/// the live config, validate, persist, and let the scheduler pick it up. Only the
/// fields present in the body are changed; the API key and port are preserved.
async fn post_config(
    State(ws): State<WebState>,
    Json(body): Json<serde_json::Value>,
) -> axum::http::StatusCode {
    let mut cur = ws.config.write().await;
    if let Some(v) = body.get("interval_minutes").and_then(|x| x.as_u64()) {
        cur.interval_minutes = v as u32;
    }
    if let Some(v) = body.get("source_zvol").and_then(|x| x.as_str()) {
        cur.source_zvol = v.to_string();
    }
    if let Some(v) = body.get("cleanup_enabled").and_then(|x| x.as_bool()) {
        cur.cleanup_enabled = v;
    }
    if let Some(v) = body.get("auto_update").and_then(|x| x.as_bool()) {
        cur.auto_update = v;
    }
    if let Some(v) = body.get("managed_pcs").and_then(|x| x.as_array()) {
        cur.managed_pcs = v
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Err(e) = cur.validate() {
        tracing::warn!("config validate failed: {e}");
        return axum::http::StatusCode::BAD_REQUEST;
    }
    if let Err(e) = cur.save(&ws.config_path) {
        tracing::warn!("config save failed: {e}");
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    }
    axum::http::StatusCode::OK
}

const GHCR_REPO: &str = "vladeg/clonesvc";

/// Pick the highest plain semver tag from GHCR tag names ("latest" and
/// non-version tags are ignored).
fn pick_latest_version(tags: &[String]) -> Option<String> {
    let mut best: Option<(u64, u64, u64, String)> = None;
    for t in tags {
        if t.chars().any(|c| !(c.is_ascii_digit() || c == '.')) {
            continue;
        }
        let parts: Vec<u64> = match t.split('.').map(|p| p.parse::<u64>()).collect::<Result<Vec<u64>, _>>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if parts.len() != 3 {
            continue;
        }
        let key = (parts[0], parts[1], parts[2]);
        if best.as_ref().map(|k| key > (k.0, k.1, k.2)).unwrap_or(true) {
            best = Some((key.0, key.1, key.2, t.clone()));
        }
    }
    best.map(|b| b.3)
}

/// Latest version tag published on GHCR (token + tags/list, unauthenticated
/// pull scope is enough for a public package).
async fn ghcr_latest_tag() -> Result<String, String> {
    let client = reqwest::Client::new();
    let tok: serde_json::Value = client
        .get(format!("https://ghcr.io/token?scope=repository:{GHCR_REPO}:pull"))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let token = tok["token"].as_str().ok_or_else(|| "ghcr: no token".to_string())?;
    let body: serde_json::Value = client
        .get(format!("https://ghcr.io/v2/{GHCR_REPO}/tags/list"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let tags: Vec<String> = body["tags"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    pick_latest_version(&tags).ok_or_else(|| "ghcr: no version tags".to_string())
}

/// POST /api/rollback: roll the named PC back to its previous clone. The
/// rollback point survives verify (ClubFoundry-style), so a problem after
/// verify can be undone.
async fn post_rollback(
    State(ws): State<WebState>,
    Json(body): Json<serde_json::Value>,
) -> axum::http::StatusCode {
    let pc = body.get("pc").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if pc.is_empty() {
        return axum::http::StatusCode::BAD_REQUEST;
    }
    let (host, key) = {
        let c = ws.config.read().await;
        (c.truenas_host.clone(), c.truenas_api_key.clone())
    };
    let api = WsTrueNas::new(&host, &key);
    let targets = clonesvc::engine::discover_targets(&api).await;
    let mut d = ws.deferred.write().await;
    match clonesvc::engine::rollback_to_prev(&api, &mut d, &pc, &targets).await {
        Ok(_) => {
            save_switch_state(&switch_state_path(), &d);
            axum::http::StatusCode::OK
        }
        Err(e) => {
            tracing::warn!("rollback for {pc} failed: {e}");
            axum::http::StatusCode::BAD_REQUEST
        }
    }
}

/// GET /api/updates/check: running version vs the latest published version.
async fn updates_check() -> Json<serde_json::Value> {
    let cur = env!("CARGO_PKG_VERSION").to_string();
    match ghcr_latest_tag().await {
        Ok(latest) => Json(serde_json::json!({
            "current": cur,
            "latest": latest,
            "available": latest != cur,
        })),
        Err(e) => Json(serde_json::json!({
            "current": cur,
            "latest": null,
            "available": false,
            "error": e,
        })),
    }
}

/// POST /api/updates/apply: ask the updater sidecar to pull and recreate the
/// container now by writing the request file it watches.
async fn updates_apply(Json(body): Json<serde_json::Value>) -> axum::http::StatusCode {
    let tag = body.get("tag").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if let Err(e) = std::fs::write(update_request_path(), serde_json::json!({ "tag": tag }).to_string()) {
        tracing::warn!("update request write failed: {e}");
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    }
    axum::http::StatusCode::OK
}

/// Manual create/recreate: set the managed PCs from the checked list and wake the
/// scheduler to run a cycle immediately, so targets/clones for those PCs are
/// created now (not waiting for the next scheduled cycle).
async fn post_create(
    State(ws): State<WebState>,
    Json(body): Json<serde_json::Value>,
) -> axum::http::StatusCode {
    let pcs: Vec<String> = body
        .get("pcs")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    // Manual recreate for the selected PCs only: stored as a one-off manual
    // selection (taken and cleared by the scheduler), so the schedule keeps
    // managing all PCs regardless of this choice.
    {
        let mut m = ws.manual.lock().await;
        *m = pcs;
    }
    ws.notify.notify_one();
    axum::http::StatusCode::OK
}

async fn get_status(State(ws): State<WebState>) -> Json<serde_json::Value> {
    let mut val = {
        let s = ws.status.read().await;
        serde_json::to_value(&*s).unwrap_or_default()
    };
    val["memory_kb"] = serde_json::json!(read_rss_kb());
    // Reference clock: the TrueNAS server's clock (cached, refreshed at most
    // every 30s). Falls back to the local clock when TrueNAS is unreachable, so
    // the dashboard never goes blank.
    let now = {
        let mut g = ws.server_clock.lock().await;
        if g.0 == 0 || g.1.elapsed() > std::time::Duration::from_secs(30) {
            let host = {
                let c = ws.config.read().await;
                c.truenas_host.clone()
            };
            if let Some(t) = clonesvc::truenas::truenas_server_now(&host).await {
                *g = (t, std::time::Instant::now());
            }
        }
        if g.0 > 0 {
            g.0
        } else {
            now_secs()
        }
    };
    val["now"] = serde_json::json!(now);
    val["server_now"] = serde_json::json!(now);
    // interval so the dashboard can compute a per-PC countdown (clone creation +
    // interval) instead of one global value.
    val["interval_minutes"] = {
        let c = ws.config.read().await;
        serde_json::json!(c.interval_minutes)
    };
    Json(val)
}

/// Event journal: newest events, pruned to a
/// 30-day retention window so the file stays bounded.
async fn get_history() -> Json<serde_json::Value> {
    let events = clonesvc::history::load_and_prune(&clonesvc::history::history_path(), 30, 500);
    Json(serde_json::json!({ "events": events }))
}

/// Stage 6: the durable task queue — pending per-PC switch operations with their
/// retry state, read from the persisted switch store (survives restart). A PC
/// with no pending_clone has no queued switch and is omitted.
async fn get_tasks(State(ws): State<WebState>) -> Json<serde_json::Value> {
    let d = ws.deferred.read().await;
    let tasks: Vec<serde_json::Value> = d
        .iter()
        .filter_map(|(pc, st)| {
            st.pending_clone.clone()?;
            Some(serde_json::json!({
                "pc": pc,
                "kind": "switch",
                "pending_clone": st.pending_clone,
                "status": st.status,
                "attempts": st.consecutive_failures,
                "breaker_open_until": st.breaker_open_until,
                "confirmed": st.confirmed,
            }))
        })
        .collect();
    Json(serde_json::json!({ "tasks": tasks }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_highest_semver_tag() {
        let tags: Vec<String> = ["latest", "0.9.0", "0.14.0", "0.13.3", "main-1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(pick_latest_version(&tags).as_deref(), Some("0.14.0"));
        assert_eq!(pick_latest_version(&["latest".to_string()]).as_deref(), None);
    }
}
