use crate::truenas::{IscsiTarget, TrueNasApi};
use tracing::info;

#[derive(Debug, PartialEq)]
pub struct CycleResult {
    pub snapshot_name: String,
    pub cloned_pcs: usize,
}

/// Discover PCs from existing iSCSI targets on TrueNAS (no manual PC list needed).
pub async fn discover_targets(api: &dyn TrueNasApi) -> Vec<IscsiTarget> {
    api.iscsi_target_list().await
}

/// Один цикл: снапшот мастера → для каждого найденного таргета клон + переключение
/// его экстента на новый клон (switch). Идемпотентен: переиспользует существующий
/// снапшот. НИЧЕГО не удаляет — очистка отдельная, по флагу.
pub async fn run_cycle(
    api: &dyn TrueNasApi,
    source_zvol: &str,
    targets: &[IscsiTarget],
    snapshot_name: &str,
) -> Result<CycleResult, String> {
    let existing = api.snapshot_list(source_zvol).await;
    let snap = match existing.iter().find(|s| s.name == snapshot_name) {
        Some(s) => s.clone(),
        None => api.snapshot_create(source_zvol, snapshot_name).await?,
    };
    let mut cloned = 0usize;
    for t in targets {
        let ver = snapshot_name.trim_start_matches("snp-");
        let clone_dst = format!("Games/cln-{}-{}", t.name, ver);
        if let Err(e) = api.snapshot_clone(&snap.id, &clone_dst).await {
            tracing::warn!("clone {} failed: {e}", clone_dst);
            continue;
        }
        if let Err(e) = api.extent_update_disk(t.extent_id, &format!("zvol/{clone_dst}")).await {
            tracing::warn!("extent switch for {} failed: {e}", t.name);
        }
        cloned += 1;
    }
    Ok(CycleResult {
        snapshot_name: snap.name,
        cloned_pcs: cloned,
    })
}

/// Online-aware cycle (ClubFoundry-style): prestage a clone for every target, but
/// switch the extent ONLY for OFFLINE PCs. Online PCs keep their current clone
/// (the running game isn't disturbed); their switch is deferred until the PC
/// reconnects. Returns (switched, deferred) PC names.
pub async fn run_cycle_online(
    api: &dyn TrueNasApi,
    source_zvol: &str,
    targets: &[IscsiTarget],
    snapshot_name: &str,
    online: &[String],
) -> Result<(Vec<String>, Vec<(String, String)>), String> {
    let existing = api.snapshot_list(source_zvol).await;
    let snap = match existing.iter().find(|s| s.name == snapshot_name) {
        Some(s) => s.clone(),
        None => api.snapshot_create(source_zvol, snapshot_name).await?,
    };
    let is_online = |name: &str| online.iter().any(|o| o.eq_ignore_ascii_case(name));
    let mut switched = Vec::new();
    let mut deferred: Vec<(String, String)> = Vec::new(); // (pc, pending clone)
    for t in targets {
        let ver = snapshot_name.trim_start_matches("snp-");
        let clone_dst = format!("Games/cln-{}-{}", t.name, ver);
        if let Err(e) = api.snapshot_clone(&snap.id, &clone_dst).await {
            tracing::warn!("clone {} failed: {e}", clone_dst);
            continue;
        }
        if is_online(&t.name) {
            // defer: PC is on its clone (game running); switch later on reconnect.
            deferred.push((t.name.clone(), clone_dst));
        } else if let Err(e) = api.extent_update_disk(t.extent_id, &format!("zvol/{clone_dst}")).await {
            tracing::warn!("extent switch for {} failed: {e}", t.name);
        } else {
            switched.push(t.name.clone());
        }
    }
    Ok((switched, deferred))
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
            pcs.push(g.comment.trim().to_string());
        } else {
            for i in &g.initiators {
                pcs.push(i.clone());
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
pub async fn cleanup_unused_clones(
    api: &dyn TrueNasApi,
    prefix: &str,
    keep_version: &str,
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
        // one failed delete must not stop the rest of the cleanup.
        match api.dataset_delete(c).await {
            Ok(_) => deleted.push(c.clone()),
            Err(e) => tracing::warn!("delete clone {} failed: {e}", c),
        }
    }
    Ok(deleted)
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
        let res = run_cycle(&m, "Games/zvolnew", &two_targets(), "snp-test").await.unwrap();
        assert_eq!(res.snapshot_name, "snp-test");
        assert_eq!(res.cloned_pcs, 2);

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
        let res = run_cycle(&m, "Games/zvolnew", &two_targets(), "snp-dup").await.unwrap();
        assert_eq!(res.snapshot_name, "snp-dup");
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("snapshot_create")), "повторный запуск не плодит снапшот");
        assert!(calls.iter().any(|c| c.contains("snapshot_clone")));
        assert!(calls.iter().any(|c| c.contains("extent_update_disk")));
    }

    #[tokio::test]
    async fn cycle_with_no_targets_only_snapshots() {
        let m = MockTrueNas::default();
        let res = run_cycle(&m, "Games/zvolnew", &[], "snp-x").await.unwrap();
        assert_eq!(res.cloned_pcs, 0);
        let calls = m.calls.lock().unwrap();
        // snapshot_list + snapshot_create, без клонов/переключений
        assert_eq!(calls.len(), 2);
    }

    #[tokio::test]
    async fn run_cycle_online_defers_online_switches_offline() {
        let m = MockTrueNas::default();
        let targets = two_targets(); // pc1 (extent 10), pc2 (extent 20)
        let (switched, deferred) =
            run_cycle_online(&m, "Games/zvolnew", &targets, "snp-t", &["pc1".to_string()])
                .await
                .unwrap();
        // pc1 online -> deferred (extent NOT switched); pc2 offline -> switched.
        assert_eq!(switched, vec!["pc2".to_string()]);
        assert_eq!(deferred.len(), 1);
        assert_eq!(deferred[0].0, "pc1");
        let calls = m.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.contains("extent_update_disk e20")), "pc2 switched");
        assert!(!calls.iter().any(|c| c.contains("extent_update_disk e10")), "pc1 deferred");
        // both clones created (prestage)
        assert!(calls.iter().any(|c| c.contains("snapshot_clone")));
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
            Extent { id: 1, name: "e1".into(), disk: "zvol/Games/cln-pc1-2".into() },
            Extent { id: 2, name: "e2".into(), disk: "zvol/Games/cln-pc2-1".into() },
        ];
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "2").await.unwrap();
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
        let deleted = cleanup_unused_clones(&m, "Games/cln-", "3").await.unwrap();
        // just-created clone is kept even though no extent references it yet.
        assert!(deleted.is_empty());
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("dataset_delete")));
    }
}