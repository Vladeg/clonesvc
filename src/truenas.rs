use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SystemInfo {
    pub hostname: String,
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Extent {
    pub id: i64,
    pub name: String,
    pub disk: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Target {
    pub id: i64,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TargetExtent {
    pub id: i64,
    pub target: i64,
    pub extent: i64,
    pub lunid: i64,
}

/// Абстракция TrueNAS API — движок (engine) зависит от неё, а не от HTTP.
/// В тестах подставляется MockTrueNas; в проде — ReqwestTrueNas (следующий stage).
#[async_trait::async_trait]
pub trait TrueNasApi: Send + Sync {
    async fn system_info(&self) -> Result<SystemInfo, String>;
    async fn snapshot_create(&self, dataset: &str, name: &str) -> Result<Snapshot, String>;
    async fn snapshot_list(&self, dataset: &str) -> Vec<Snapshot>;
    async fn snapshot_clone(&self, snapshot: &str, dataset_dst: &str) -> Result<(), String>;
    async fn snapshot_delete(&self, name: &str) -> Result<(), String>;
    async fn extent_create(&self, name: &str, disk: &str) -> Result<Extent, String>;
    async fn target_create(&self, name: &str) -> Result<Target, String>;
    async fn targetextent_create(&self, target: i64, extent: i64, lunid: i64) -> Result<TargetExtent, String>;
}

/// Mock для тестов engine: фиксирует вызовы, возвращает правдоподобные значения.
#[derive(Default)]
pub struct MockTrueNas {
    pub calls: std::sync::Mutex<Vec<String>>,
    pub snapshots: std::sync::Mutex<Vec<Snapshot>>,
}

impl MockTrueNas {
    fn log(&self, entry: &str) {
        self.calls.lock().unwrap().push(entry.to_string());
    }
}

#[async_trait::async_trait]
impl TrueNasApi for MockTrueNas {
    async fn system_info(&self) -> Result<SystemInfo, String> {
        self.log("system_info");
        Ok(SystemInfo { hostname: "truenas".into(), version: "25.10.1".into() })
    }
    async fn snapshot_create(&self, dataset: &str, name: &str) -> Result<Snapshot, String> {
        self.log(&format!("snapshot_create {dataset}@{name}"));
        Ok(Snapshot { id: format!("{dataset}@{name}"), name: name.to_string() })
    }
    async fn snapshot_list(&self, _dataset: &str) -> Vec<Snapshot> {
        self.log("snapshot_list");
        self.snapshots.lock().unwrap().clone()
    }
    async fn snapshot_clone(&self, snapshot: &str, dataset_dst: &str) -> Result<(), String> {
        self.log(&format!("snapshot_clone {snapshot} -> {dataset_dst}"));
        Ok(())
    }
    async fn snapshot_delete(&self, name: &str) -> Result<(), String> {
        self.log(&format!("snapshot_delete {name}"));
        Ok(())
    }
    async fn extent_create(&self, name: &str, disk: &str) -> Result<Extent, String> {
        self.log(&format!("extent_create {name} {disk}"));
        Ok(Extent { id: 1, name: name.to_string(), disk: disk.to_string() })
    }
    async fn target_create(&self, name: &str) -> Result<Target, String> {
        self.log(&format!("target_create {name}"));
        Ok(Target { id: 1, name: name.to_string() })
    }
    async fn targetextent_create(&self, target: i64, extent: i64, lunid: i64) -> Result<TargetExtent, String> {
        self.log(&format!("targetextent_create t{target} e{extent} l{lunid}"));
        Ok(TargetExtent { id: 1, target, extent, lunid })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_roundtrip() {
        let s = Snapshot { id: "Games/zvolnew@snp-1".into(), name: "snp-1".into() };
        let j = serde_json::to_string(&s).unwrap();
        let d: Snapshot = serde_json::from_str(&j).unwrap();
        assert_eq!(d, s);
    }

    #[tokio::test]
    async fn mock_api_records_calls() {
        let m = MockTrueNas::default();
        m.system_info().await.unwrap();
        m.snapshot_create("Games/zvolnew", "snp-1").await.unwrap();
        m.snapshot_clone("Games/zvolnew@snp-1", "Games/cln-1").await.unwrap();
        let calls = m.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].contains("system_info"));
        assert!(calls[1].contains("snapshot_create"));
        assert!(calls[2].contains("snapshot_clone"));
    }

    #[tokio::test]
    async fn mock_full_iscsi_chain() {
        let m = MockTrueNas::default();
        let ext = m.extent_create("ext-trg1", "zvol/Games/cln-trg1").await.unwrap();
        let tgt = m.target_create("trg1").await.unwrap();
        let te = m.targetextent_create(tgt.id, ext.id, 0).await.unwrap();
        assert_eq!(te.target, tgt.id);
        assert_eq!(te.extent, ext.id);
        assert_eq!(te.lunid, 0);
    }
}