use crate::config::Config;
use crate::truenas::TrueNasApi;

#[derive(Debug, PartialEq)]
pub struct CycleResult {
    pub snapshot_name: String,
    pub cloned_pcs: usize,
}

/// Один цикл обновления: снапшот мастера → для каждого ПК клон + iSCSI-цепочка
/// (extent → target → targetextent). Переключение при ребуте и очистку старых
/// версий добавим следующих stage-ами; здесь базовый цикл.
pub async fn run_cycle(
    api: &dyn TrueNasApi,
    cfg: &Config,
    snapshot_name: &str,
) -> Result<CycleResult, String> {
    // Идемпотентность (ub-mode): если снапшот с таким именем уже есть —
    // переиспользуем его, повторный запуск не плодит дубли.
    let existing = api.snapshot_list(&cfg.source_zvol).await;
    let snap = match existing.iter().find(|s| s.name == snapshot_name) {
        Some(s) => s.clone(),
        None => api.snapshot_create(&cfg.source_zvol, snapshot_name).await?,
    };
    for pc in &cfg.pcs {
        let clone_dst = format!("Games/cln-{}", pc.name);
        api.snapshot_clone(&snap.id, &clone_dst).await?;
        let ext = api
            .extent_create(&format!("ext-{}", pc.name), &format!("zvol/{clone_dst}"))
            .await?;
        let tgt = api.target_create(&format!("trg-{}", pc.name)).await?;
        api.targetextent_create(tgt.id, ext.id, 0).await?;
    }
    Ok(CycleResult {
        snapshot_name: snap.name,
        cloned_pcs: cfg.pcs.len(),
    })
}

/// Состояние одного ПК: на каком снапшоте мастера он сейчас.
#[derive(Debug, Clone)]
pub struct PcState {
    pub name: String,
    pub current_version: Option<String>,
}

/// Удалить снапшоты мастера, которые ни один ПК не использует сейчас.
/// Снапшот, на котором стоит хоть один ПК (current_version), остаётся;
/// свободные удаляются. Это и есть «чистка старых версий по использованию».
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
        .filter(|name| !used.contains(name))
        .collect();
    for name in &to_delete {
        api.snapshot_delete(name).await?;
    }
    Ok(to_delete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Pc};
    use crate::truenas::{MockTrueNas, Snapshot};

    #[tokio::test]
    async fn cycle_creates_snapshot_and_per_pc_chain() {
        let mut cfg = Config::default();
        cfg.pcs.push(Pc { name: "pc1".into(), iqn: "iqn.pc1".into() });
        cfg.pcs.push(Pc { name: "pc2".into(), iqn: "iqn.pc2".into() });
        let m = MockTrueNas::default();
        let res = run_cycle(&m, &cfg, "snp-test").await.unwrap();
        assert_eq!(res.snapshot_name, "snp-test");
        assert_eq!(res.cloned_pcs, 2);

        let calls = m.calls.lock().unwrap();
        // snapshot_list + snapshot_create + (clone + extent + target + targetextent) * 2 = 2 + 8 = 10
        assert_eq!(calls.len(), 10);
        assert!(calls[0].contains("snapshot_list"));
        assert!(calls[1].contains("snapshot_create"));
        assert!(calls[2].contains("snapshot_clone"));
        assert!(calls.iter().any(|c| c.contains("extent_create")));
        assert!(calls.iter().any(|c| c.contains("target_create")));
        assert!(calls.iter().any(|c| c.contains("targetextent_create")));
    }

    #[tokio::test]
    async fn cycle_is_idempotent_reuses_existing_snapshot() {
        let mut cfg = Config::default();
        cfg.pcs.push(Pc { name: "pc1".into(), iqn: "iqn.pc1".into() });
        let m = MockTrueNas::default();
        // снапшот уже существует — повторный запуск не должен создавать новый
        *m.snapshots.lock().unwrap() = vec![Snapshot { id: "Games/zvolnew@snp-dup".into(), name: "snp-dup".into() }];
        let res = run_cycle(&m, &cfg, "snp-dup").await.unwrap();
        assert_eq!(res.snapshot_name, "snp-dup");
        let calls = m.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.contains("snapshot_create")), "повторный запуск не должен плодить снапшот");
        // но клон + iSCSI-цепочка для ПК выполнены
        assert!(calls.iter().any(|c| c.contains("snapshot_clone")));
        assert!(calls.iter().any(|c| c.contains("targetextent_create")));
    }

    #[tokio::test]
    async fn cycle_with_no_pcs_only_snapshots() {
        let cfg = Config::default(); // pcs пуст
        let m = MockTrueNas::default();
        let res = run_cycle(&m, &cfg, "snp-x").await.unwrap();
        assert_eq!(res.cloned_pcs, 0);
        let calls = m.calls.lock().unwrap();
        // snapshot_list + snapshot_create, без iSCSI-цепочки (ПК нет)
        assert_eq!(calls.len(), 2);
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
        assert!(calls.iter().any(|c| c == "snapshot_delete snp-1"));
        assert!(calls.iter().any(|c| c == "snapshot_delete snp-3"));
        assert!(!calls.iter().any(|c| c == "snapshot_delete snp-2"));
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
}