use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// iSCSI logical block size clonesvc provisions on extents (4Kn sectors):
/// TrueNAS defaults new extents to 512, the game disks expect 4096.
const LB_SIZE: i64 = 4096;

/// TrueNAS server's current time (epoch seconds), read from the HTTP `Date`
/// response header of a lightweight request. The dashboard uses this as its
/// reference clock so relative times ("назад", "до обновления") match the
/// TrueNAS server clock rather than a possibly-skewed local container clock.
pub async fn truenas_server_now(host: &str) -> Option<u64> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()?;
    let res = client
        .get(format!("{}/api/v2.0/system/info", host.trim_end_matches('/')))
        .send()
        .await
        .ok()?;
    let date = res.headers().get(reqwest::header::DATE)?.to_str().ok()?;
    parse_http_date(date)
}

/// Parse an RFC 7231 IMF-fixdate ("Wed, 31 Dec 2026 23:00:00 GMT") to epoch
/// seconds. The weekday prefix and trailing zone are tolerated; the day may be
/// one or two digits. Returns None when the shape is unrecognised.
fn parse_http_date(s: &str) -> Option<u64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let toks: Vec<&str> = s.split_whitespace().collect();
    let mi = toks
        .iter()
        .position(|t| MONTHS.iter().any(|m| m.eq_ignore_ascii_case(t)))?;
    if mi == 0 || mi + 2 >= toks.len() {
        return None;
    }
    let day: u64 = toks[mi - 1].parse().ok()?;
    let month = (MONTHS.iter().position(|m| m.eq_ignore_ascii_case(toks[mi]))? as u64) + 1;
    let year: u64 = toks[mi + 1].parse().ok()?;
    let tp: Vec<&str> = toks[mi + 2].split(':').collect();
    if tp.len() != 3 {
        return None;
    }
    let hh: u64 = tp[0].parse().ok()?;
    let mm: u64 = tp[1].parse().ok()?;
    let ss: u64 = tp[2].parse().ok()?;
    // days from epoch (Howard Hinnant), same arithmetic as parse_iso_epoch.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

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
    /// ZVOL identity — unique per clone; used by VERIFY to confirm the extent
    /// points at the expected new clone (serial/naa identity).
    pub serial: String,
    pub naa: String,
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

/// discovered iSCSI target with its current extent (what the PC sees now)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct IscsiTarget {
    pub id: i64,
    pub name: String,
    pub iqn: String,
    pub extent_id: i64,
    pub extent_disk: String,
}

/// iSCSI initiator group — source of PC list (comment or initiators = PC names).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct IscsiInitiator {
    pub id: i64,
    pub initiators: Vec<String>,
    pub comment: String,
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
    /// list existing iSCSI targets with their current extent (PC discovery)
    async fn iscsi_target_list(&self) -> Vec<IscsiTarget>;
    /// list iSCSI initiator groups (PC discovery — which PCs exist)
    async fn iscsi_initiator_list(&self) -> Vec<IscsiInitiator>;
    /// names of targets with an active iSCSI session (PCs currently connected)
    async fn iscsi_online_targets(&self) -> Vec<String>;
    /// (target name, initiator IP) pairs from active iSCSI sessions — the PC's
    /// IP for ICMP liveness probing.
    async fn iscsi_session_ips(&self) -> Vec<(String, String)>;
    /// list dataset names under a prefix (e.g. "Games/cln-") — for clone cleanup
    async fn dataset_list(&self, prefix: &str) -> Vec<String>;
    /// used-bytes of a dataset/zvol (source-change gate signal).
    /// `None` when unavailable — callers must fail OPEN (treat as changed).
    async fn dataset_used_bytes(&self, dataset: &str) -> Option<u64>;
    /// creation time (epoch seconds) of a dataset — used by the cleanup buffer
    /// so a just-created clone is not deleted before the rollback window closes.
    async fn dataset_created_at(&self, dataset: &str) -> Option<u64>;
    /// referenced bytes of a live dataset (source-change gate signal pair).
    async fn dataset_referenced(&self, dataset: &str) -> Option<u64>;
    /// (used, referenced) bytes of a snapshot (source-change gate signal pair).
    async fn snapshot_props(&self, dataset: &str, snapshot: &str) -> Option<(u64, u64)>;
    /// (free, size) bytes of a pool (capacity pre-check).
    async fn pool_space(&self, pool: &str) -> Option<(u64, u64)>;
    /// list iSCSI extents (id, name, disk) — which clones are in use
    async fn extent_list(&self) -> Vec<Extent>;
    /// delete a dataset (ZVOL clone) by name
    async fn dataset_delete(&self, name: &str) -> Result<(), String>;
    /// re-point an existing extent's backing ZVOL to a new clone (switch)
    async fn extent_update_disk(&self, extent_id: i64, disk: &str) -> Result<(), String>;
}

/// Mock для тестов engine: фиксирует вызовы, возвращает правдоподобные значения.
#[derive(Default)]
pub struct MockTrueNas {
    pub calls: std::sync::Mutex<Vec<String>>,
    pub snapshots: std::sync::Mutex<Vec<Snapshot>>,
    pub targets: std::sync::Mutex<Vec<IscsiTarget>>,
    pub initiators: std::sync::Mutex<Vec<IscsiInitiator>>,
    pub datasets: std::sync::Mutex<Vec<String>>,
    pub extents: std::sync::Mutex<Vec<Extent>>,
    pub online: std::sync::Mutex<Vec<String>>,
    pub session_ips: std::sync::Mutex<Vec<(String, String)>>,
    pub used_bytes: std::sync::Mutex<Option<u64>>,
    pub created_at: std::sync::Mutex<Option<u64>>,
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
        Ok(Extent { id: 1, name: name.to_string(), disk: disk.to_string(), serial: String::new(), naa: String::new() })
    }
    async fn target_create(&self, name: &str) -> Result<Target, String> {
        self.log(&format!("target_create {name}"));
        Ok(Target { id: 1, name: name.to_string() })
    }
    async fn targetextent_create(&self, target: i64, extent: i64, lunid: i64) -> Result<TargetExtent, String> {
        self.log(&format!("targetextent_create t{target} e{extent} l{lunid}"));
        Ok(TargetExtent { id: 1, target, extent, lunid })
    }
    async fn iscsi_target_list(&self) -> Vec<IscsiTarget> {
        self.log("iscsi_target_list");
        self.targets.lock().unwrap().clone()
    }
    async fn iscsi_initiator_list(&self) -> Vec<IscsiInitiator> {
        self.log("iscsi_initiator_list");
        self.initiators.lock().unwrap().clone()
    }
    async fn iscsi_online_targets(&self) -> Vec<String> {
        self.log("iscsi_online_targets");
        self.online.lock().unwrap().clone()
    }
    async fn iscsi_session_ips(&self) -> Vec<(String, String)> {
        self.log("iscsi_session_ips");
        self.session_ips.lock().unwrap().clone()
    }
    async fn dataset_list(&self, _prefix: &str) -> Vec<String> {
        self.log("dataset_list");
        self.datasets.lock().unwrap().clone()
    }
    async fn dataset_used_bytes(&self, _dataset: &str) -> Option<u64> {
        self.log("dataset_used_bytes");
        *self.used_bytes.lock().unwrap()
    }
    async fn dataset_created_at(&self, _dataset: &str) -> Option<u64> {
        self.log("dataset_created_at");
        *self.created_at.lock().unwrap()
    }
    async fn dataset_referenced(&self, _dataset: &str) -> Option<u64> {
        self.log("dataset_referenced");
        None
    }
    async fn snapshot_props(&self, _dataset: &str, _snapshot: &str) -> Option<(u64, u64)> {
        self.log("snapshot_props");
        None
    }
    async fn pool_space(&self, _pool: &str) -> Option<(u64, u64)> {
        self.log("pool_space");
        None
    }
    async fn extent_list(&self) -> Vec<Extent> {
        self.log("extent_list");
        self.extents.lock().unwrap().clone()
    }
    async fn dataset_delete(&self, name: &str) -> Result<(), String> {
        self.log(&format!("dataset_delete {name}"));
        Ok(())
    }
    async fn extent_update_disk(&self, extent_id: i64, disk: &str) -> Result<(), String> {
        self.log(&format!("extent_update_disk e{extent_id} -> {disk}"));
        Ok(())
    }
}

/// Конкретный HTTP-клиент к TrueNAS API v2 (`/api/v2.0`, Bearer по API-ключу).
pub struct ReqwestTrueNas {
    client: reqwest::Client,
    base: String,
    api_key: String,
}

/// Recursively collect dataset names (full ZFS path) matching `prefix`,
/// descending into nested `children` (the /pool/dataset response is a tree).
fn collect_dataset_names(v: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(name) = item["name"].as_str().or_else(|| item["id"].as_str()) {
                if name.starts_with(prefix) {
                    out.push(name.to_string());
                }
            }
            if let Some(children) = item["children"].as_array() {
                collect_dataset_names(&serde_json::Value::Array(children.clone()), prefix, out);
            }
        }
    }
}

/// Find a dataset by id/name in a `/pool/dataset` tree and return its
/// `usedbydataset` byte count. `None` when absent or unparsable (callers fail
/// open — treat unknown as "changed").
fn find_used_bytes(v: &serde_json::Value, dataset: &str) -> Option<u64> {
    if let Some(arr) = v.as_array() {
        for item in arr {
            let id = item["id"].as_str().or_else(|| item["name"].as_str()).unwrap_or("");
            if id.eq_ignore_ascii_case(dataset) {
                if let Some(n) = item["usedbydataset"]["parsed"].as_u64() {
                    return Some(n);
                }
                if let Some(n) = item["used"]["parsed"].as_u64() {
                    return Some(n);
                }
                return None;
            }
            if let Some(children) = item["children"].as_array() {
                if let Some(n) = find_used_bytes(&serde_json::Value::Array(children.clone()), dataset) {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Extract an epoch-seconds timestamp from a TrueNAS datetime field, which may
/// be `{parsed: {$date: <ms>}}`, `{parsed: <iso string>}`, or `{rawvalue: <...>}`.
fn epoch_from_dt(v: &serde_json::Value) -> Option<u64> {
    if let Some(ms) = v["parsed"]["$date"].as_u64() {
        return Some(ms / 1000);
    }
    if let Some(s) = v["parsed"].as_str() {
        // "2026-12-30T18:06:50.128Z" -> parse the leading date-time crudely.
        if let Some(epoch) = parse_iso_epoch(s) {
            return Some(epoch);
        }
    }
    None
}

/// Minimal ISO-8601 -> epoch-seconds parser (no external crate): handles the
/// `YYYY-MM-DDTHH:MM:SS(.frac)?(Z|+hh:mm)?` shape TrueNAS returns.
fn parse_iso_epoch(s: &str) -> Option<u64> {
    let b: Vec<u8> = s.bytes().collect();
    let num = |a: usize, n: usize| -> Option<u64> {
        std::str::from_utf8(&b.get(a..a + n)?).ok()?.parse().ok()
    };
    let year = num(0, 4)?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let month = num(5, 2)?;
    let day = num(8, 2)?;
    let (hh, mm, ss) = if b.len() > 19 && b.get(10) == Some(&b'T') {
        (num(11, 2)?, num(14, 2)?, num(17, 2)?)
    } else {
        (0, 0, 0)
    };
    // days from epoch (Howard Hinnant's algorithm), then pack y/md/h/ms.
    // `y` is unsigned (years are positive), so the era branch collapses.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

/// Find a dataset in a `/pool/dataset` tree and return its creation epoch.
fn find_created_at(v: &serde_json::Value, dataset: &str) -> Option<u64> {
    if let Some(arr) = v.as_array() {
        for item in arr {
            let id = item["id"].as_str().or_else(|| item["name"].as_str()).unwrap_or("");
            if id.eq_ignore_ascii_case(dataset) {
                return epoch_from_dt(&item["creation"]);
            }
            if let Some(children) = item["children"].as_array() {
                if let Some(t) = find_created_at(&serde_json::Value::Array(children.clone()), dataset) {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// referenced bytes of a dataset in a `/pool/dataset` tree.
fn find_referenced(v: &serde_json::Value, dataset: &str) -> Option<u64> {
    if let Some(arr) = v.as_array() {
        for item in arr {
            let id = item["id"].as_str().or_else(|| item["name"].as_str()).unwrap_or("");
            if id.eq_ignore_ascii_case(dataset) {
                return item["usedbydataset"]["parsed"].as_u64().or_else(|| item["used"]["parsed"].as_u64());
            }
            if let Some(children) = item["children"].as_array() {
                if let Some(n) = find_referenced(&serde_json::Value::Array(children.clone()), dataset) {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// (used, referenced) of a snapshot from a `/pool/snapshot` list.
fn find_snapshot_props(v: &serde_json::Value, snapshot: &str) -> Option<(u64, u64)> {
    v.as_array().and_then(|a| a.iter().find(|s| {
        let name = s["snapshot_name"]
            .as_str()
            .or_else(|| s["name"].as_str().and_then(|n| n.rsplit_once('@').map(|(_, n)| n)))
            .or_else(|| s["id"].as_str().and_then(|n| n.rsplit_once('@').map(|(_, n)| n)));
        name.is_some_and(|n| n.eq_ignore_ascii_case(snapshot))
    }))
    .and_then(|s| {
        let used = s["properties"]["used"]["parsed"].as_u64().or_else(|| s["used"]["parsed"].as_u64());
        let referenced = s["properties"]["referenced"]["parsed"].as_u64().or_else(|| s["referenced"]["parsed"].as_u64());
        Some((used?, referenced?))
    })
}

/// Target names from iSCSI session entries: prefer `target_alias`, else the
/// target IQN suffix after the last ":" (e.g. "iqn...ctl:b2x20" -> "b2x20").
fn session_target_names(sessions: &[serde_json::Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in sessions {
        let name = s["target_alias"]
            .as_str()
            .map(|n| n.to_string())
            .or_else(|| s["target"].as_str().and_then(|t| t.rsplit_once(':').map(|(_, n)| n.to_string())));
        if let Some(n) = name {
            let nl = n.to_lowercase();
            if !out.iter().any(|x| x.to_lowercase() == nl) {
                out.push(n);
            }
        }
    }
    out
}

/// (target name, initiator IP) pairs from iSCSI session entries. The initiator
/// IP is what we ICMP-probe for liveness. Deduplicated by target name.
fn session_target_ips(sessions: &[serde_json::Value]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for s in sessions {
        let name = s["target_alias"]
            .as_str()
            .map(|n| n.to_string())
            .or_else(|| s["target"].as_str().and_then(|t| t.rsplit_once(':').map(|(_, n)| n.to_string())));
        let ip = s["initiator_addr"].as_str().map(|i| i.to_string());
        if let (Some(n), Some(ip)) = (name, ip) {
            if !ip.is_empty() && !out.iter().any(|(x, _)| x.eq_ignore_ascii_case(&n)) {
                out.push((n, ip));
            }
        }
    }
    out
}

impl ReqwestTrueNas {
    pub fn new(host: &str, api_key: &str) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
            base: format!("{}/api/v2.0", host.trim_end_matches('/')),
            api_key: api_key.to_string(),
        }
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response, String> {
        let res = self.client
            .get(format!("{}{}", self.base, path))
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        ok_status(res, path).await
    }

    async fn post_json(&self, path: &str, body: &serde_json::Value) -> Result<reqwest::Response, String> {
        let res = self.client
            .post(format!("{}{}", self.base, path))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        ok_status(res, path).await
    }

    async fn delete(&self, path: &str) -> Result<reqwest::Response, String> {
        let res = self.client
            .delete(format!("{}{}", self.base, path))
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        ok_status(res, path).await
    }

    async fn put_json(&self, path: &str, body: &serde_json::Value) -> Result<reqwest::Response, String> {
        let res = self.client
            .put(format!("{}{}", self.base, path))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        ok_status(res, path).await
    }
}

/// Surface non-2xx responses as errors instead of silently treating them as Ok.
async fn ok_status(res: reqwest::Response, path: &str) -> Result<reqwest::Response, String> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    let body = res.text().await.unwrap_or_default();
    Err(format!("HTTP {} for {}: {}", status.as_u16(), path, body.trim()))
}

#[async_trait::async_trait]
impl TrueNasApi for ReqwestTrueNas {
    async fn system_info(&self) -> Result<SystemInfo, String> {
        let res = self.get("/system/info").await?;
        let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
        Ok(SystemInfo {
            hostname: v["hostname"].as_str().unwrap_or("").to_string(),
            version: v["version"].as_str().unwrap_or("").to_string(),
        })
    }

    async fn snapshot_create(&self, dataset: &str, name: &str) -> Result<Snapshot, String> {
        let body = serde_json::json!({ "dataset": dataset, "name": name });
        let res = match self.post_json("/pool/snapshot", &body).await {
            Ok(r) => r,
            // idempotent: snapshot already exists — treat as success.
            Err(e) if e.contains("already exists") => {
                return Ok(Snapshot { id: format!("{dataset}@{name}"), name: name.to_string() });
            }
            Err(e) => return Err(e),
        };
        let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
        Ok(Snapshot {
            id: v["id"].as_str().unwrap_or("").to_string(),
            name: name.to_string(),
        })
    }

    async fn snapshot_list(&self, dataset: &str) -> Vec<Snapshot> {
        match self.get(&format!("/pool/snapshot?dataset={dataset}")).await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                v.as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| {
                                let id = s["id"].as_str().unwrap_or("").to_string();
                                // short snapshot name: prefer "snapshot_name", else derive
                                // from "id" (dataset@snap). NOTE: the "name" field is the
                                // full path, not the short name.
                                let name = s["snapshot_name"]
                                    .as_str()
                                    .map(|n| n.to_string())
                                    .or_else(|| id.rsplit_once('@').map(|(_, n)| n.to_string()))
                                    .or_else(|| s["name"].as_str().map(|n| n.to_string()))?;
                                Some(Snapshot { id, name })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            }
            Err(_) => Vec::new(),
        }
    }

    async fn snapshot_clone(&self, snapshot: &str, dataset_dst: &str) -> Result<(), String> {
        let body = serde_json::json!({ "snapshot": snapshot, "dataset_dst": dataset_dst });
        match self.post_json("/pool/snapshot/clone", &body).await {
            Ok(_) => Ok(()),
            // idempotent: clone already exists — treat as success.
            Err(e) if e.contains("already exists") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn snapshot_delete(&self, name: &str) -> Result<(), String> {
        // TrueNAS identifies a snapshot by its full path "dataset@snap" via the
        // /pool/snapshot/id/{id} route; encode the "/" so it is one segment.
        let encoded = name.replace('/', "%2F");
        self.delete(&format!("/pool/snapshot/id/{}", encoded)).await?;
        Ok(())
    }

    async fn extent_create(&self, name: &str, disk: &str) -> Result<Extent, String> {
        let body = serde_json::json!({ "name": name, "type": "DISK", "disk": disk, "blocksize": LB_SIZE });
        let res = match self.post_json("/iscsi/extent", &body).await {
            Ok(r) => r,
            // idempotent: extent with this name already exists (partial prior run) — reuse it.
            Err(e) if e.contains("unique") || e.contains("already exists") => {
                if let Some(ext) = self
                    .extent_list()
                    .await
                    .into_iter()
                    .find(|e| e.name.eq_ignore_ascii_case(name))
                {
                    return Ok(ext);
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
        Ok(Extent {
            id: v["id"].as_i64().unwrap_or(0),
            name: name.to_string(),
            disk: disk.to_string(),
            serial: v["serial"].as_str().unwrap_or("").to_string(),
            naa: v["naa"].as_str().unwrap_or("").to_string(),
        })
    }

    async fn target_create(&self, name: &str) -> Result<Target, String> {
        // TrueNAS requires the target name in lowercase; "toid" is not accepted.
        let lname = name.to_lowercase();
        let body = serde_json::json!({ "name": lname });
        let res = match self.post_json("/iscsi/target", &body).await {
            Ok(r) => r,
            // idempotent: target with this name already exists — reuse it.
            Err(e) if e.contains("unique") || e.contains("already exists") => {
                if let Some(t) = self
                    .iscsi_target_list()
                    .await
                    .into_iter()
                    .find(|t| t.name.eq_ignore_ascii_case(&lname))
                {
                    return Ok(Target { id: t.id, name: lname });
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
        Ok(Target {
            id: v["id"].as_i64().unwrap_or(0),
            name: lname,
        })
    }

    async fn targetextent_create(&self, target: i64, extent: i64, lunid: i64) -> Result<TargetExtent, String> {
        let body = serde_json::json!({ "target": target, "extent": extent, "lunid": lunid });
        let res = self.post_json("/iscsi/targetextent", &body).await?;
        let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
        Ok(TargetExtent {
            id: v["id"].as_i64().unwrap_or(0),
            target,
            extent,
            lunid,
        })
    }

    async fn iscsi_target_list(&self) -> Vec<IscsiTarget> {
        let targets: Vec<serde_json::Value> = match self.get("/iscsi/target").await {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => return Vec::new(),
        };
        let extents: Vec<serde_json::Value> = match self.get("/iscsi/extent").await {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let tes: Vec<serde_json::Value> = match self.get("/iscsi/targetextent").await {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let mut out = Vec::new();
        for t in &targets {
            let tid = t["id"].as_i64().unwrap_or(0);
            let name = t["name"].as_str().unwrap_or("").to_string();
            let iqn = t["iqn"].as_str().unwrap_or("").to_string();
            let te = tes.iter().find(|x| x["target"].as_i64() == Some(tid));
            let eid = te.and_then(|x| x["extent"].as_i64()).unwrap_or(0);
            let disk = extents
                .iter()
                .find(|e| e["id"].as_i64() == Some(eid))
                .and_then(|e| e["disk"].as_str())
                .unwrap_or("")
                .to_string();
            out.push(IscsiTarget { id: tid, name, iqn, extent_id: eid, extent_disk: disk });
        }
        out
    }

    async fn iscsi_initiator_list(&self) -> Vec<IscsiInitiator> {
        match self.get("/iscsi/initiator").await {
            Ok(r) => {
                let v: Vec<serde_json::Value> = r.json().await.unwrap_or_default();
                v.iter()
                    .map(|x| IscsiInitiator {
                        id: x["id"].as_i64().unwrap_or(0),
                        initiators: x["initiators"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|i| i.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        comment: x["comment"].as_str().unwrap_or("").to_string(),
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        }
    }

    async fn iscsi_online_targets(&self) -> Vec<String> {
        match self.get("/iscsi/global/sessions").await {
            Ok(r) => {
                let v: Vec<serde_json::Value> = r.json().await.unwrap_or_default();
                session_target_names(&v)
            }
            Err(_) => Vec::new(),
        }
    }

    async fn iscsi_session_ips(&self) -> Vec<(String, String)> {
        match self.get("/iscsi/global/sessions").await {
            Ok(r) => {
                let v: Vec<serde_json::Value> = r.json().await.unwrap_or_default();
                session_target_ips(&v)
            }
            Err(_) => Vec::new(),
        }
    }

    async fn dataset_list(&self, prefix: &str) -> Vec<String> {
        match self.get("/pool/dataset").await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                let mut out = Vec::new();
                collect_dataset_names(&v, prefix, &mut out);
                out
            }
            Err(_) => Vec::new(),
        }
    }

    async fn dataset_used_bytes(&self, dataset: &str) -> Option<u64> {
        match self.get("/pool/dataset").await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                find_used_bytes(&v, dataset)
            }
            Err(_) => None,
        }
    }

    async fn dataset_created_at(&self, dataset: &str) -> Option<u64> {
        match self.get("/pool/dataset").await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                find_created_at(&v, dataset)
            }
            Err(_) => None,
        }
    }

    async fn dataset_referenced(&self, dataset: &str) -> Option<u64> {
        match self.get("/pool/dataset").await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                find_referenced(&v, dataset)
            }
            Err(_) => None,
        }
    }

    async fn snapshot_props(&self, dataset: &str, snapshot: &str) -> Option<(u64, u64)> {
        match self.get(&format!("/pool/snapshot?dataset={dataset}")).await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                find_snapshot_props(&v, snapshot)
            }
            Err(_) => None,
        }
    }

    async fn pool_space(&self, pool: &str) -> Option<(u64, u64)> {
        match self.get("/pool").await {
            Ok(r) => {
                let v: serde_json::Value = r.json().await.unwrap_or_default();
                v.as_array()
                    .and_then(|a| a.iter().find(|p| p["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(pool))))
                    .and_then(|p| {
                        let free = p["free"].as_u64()?;
                        let size = p["size"].as_u64()?;
                        Some((free, size))
                    })
            }
            Err(_) => None,
        }
    }

    async fn extent_list(&self) -> Vec<Extent> {
        match self.get("/iscsi/extent").await {
            Ok(r) => {
                let v: Vec<serde_json::Value> = r.json().await.unwrap_or_default();
                v.iter()
                    .map(|e| Extent {
                        id: e["id"].as_i64().unwrap_or(0),
                        name: e["name"].as_str().unwrap_or("").to_string(),
                        disk: e["disk"].as_str().unwrap_or("").to_string(),
                        serial: e["serial"].as_str().unwrap_or("").to_string(),
                        naa: e["naa"].as_str().unwrap_or("").to_string(),
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        }
    }

    async fn dataset_delete(&self, name: &str) -> Result<(), String> {
        let encoded = name.replace('/', "%2F");
        match self.delete(&format!("/pool/dataset/id/{}", encoded)).await {
            Ok(_) => Ok(()),
            // idempotent: already gone — treat as success.
            Err(e) if e.contains("does not exist") || e.contains("not found") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn extent_update_disk(&self, extent_id: i64, disk: &str) -> Result<(), String> {
        let body = serde_json::json!({ "disk": disk, "blocksize": LB_SIZE });
        self.put_json(&format!("/iscsi/extent/id/{extent_id}"), &body).await?;
        Ok(())
    }
}

/// WebSocket JSON-RPC client for the TrueNAS API (`/api/current`). Works on
/// TrueNAS 25.04+ and 27+ (REST removed). One persistent connection owned by a
/// reader task: responses are matched by id, `collection_update` notifications
/// fire an event signal (event-driven, no polling). `params` is a flat array of
/// positional args (truenas_api_client convention).
pub struct WsTrueNas {
    tx: tokio::sync::mpsc::Sender<WsCmd>,
    /// Fired on every `collection_update` notification (event-driven trigger).
    events: Arc<tokio::sync::Notify>,
}

enum WsCmd {
    Call {
        method: String,
        params: serde_json::Value,
        reply: tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>,
    },
}

struct WsConn {
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    next_id: u64,
    pending: std::collections::HashMap<u64, tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>>,
}

impl WsTrueNas {
    pub fn new(host: &str, api_key: &str) -> Self {
        let base = host.trim_end_matches('/');
        let ws_base = base.replace("http://", "ws://").replace("https://", "wss://");
        let url = format!("{}/api/current", ws_base);
        let key = api_key.to_string();
        let (tx, rx) = tokio::sync::mpsc::channel::<WsCmd>(64);
        let events = Arc::new(tokio::sync::Notify::new());
        let ev = events.clone();
        // Spawn the connection task: connects, authenticates, then runs the
        // reader/writer loop until the connection drops; reconnects on drop.
        tokio::spawn(async move {
            let mut rx = rx;
            loop {
                match run_connection(url.clone(), key.clone(), &mut rx, ev.clone()).await {
                    Ok(()) => break,
                    Err(e) => {
                        tracing::warn!("websocket connection dropped: {e}; reconnecting in 5s");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                }
            }
        });
        Self { tx, events }
    }

    /// Send a method call and await its response.
    async fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(WsCmd::Call { method: method.to_string(), params, reply })
            .await
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Wait for the next `collection_update` event (event-driven trigger).
    pub async fn wait_event(&self) {
        self.events.notified().await;
    }

    /// Run a `*.query` method with the given filters; return the result array.
    async fn query(&self, method: &str, filters: serde_json::Value) -> Vec<serde_json::Value> {
        match self.call(method, serde_json::json!([filters])).await {
            Ok(v) => v.as_array().cloned().unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }
}

/// Owns one WebSocket connection: authenticate, then multiplex outgoing calls and
/// incoming responses/notifications. Returns Ok when the channel closes.
async fn run_connection(
    url: String,
    api_key: String,
    rx: &mut tokio::sync::mpsc::Receiver<WsCmd>,
    events: Arc<tokio::sync::Notify>,
) -> Result<(), String> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (ws, _resp) = tokio_tungstenite::connect_async(&url).await.map_err(|e| e.to_string())?;
    let mut conn = WsConn { ws, next_id: 1, pending: std::collections::HashMap::new() };

    // authenticate (blocking call on this connection)
    {
        let id = conn.next_id;
        conn.next_id += 1;
        let req = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": "auth.login_with_api_key", "params": [api_key] });
        conn.ws.send(Message::Text(req.to_string().into())).await.map_err(|e| e.to_string())?;
        // read until the auth response
        loop {
            let msg = conn.ws.next().await.ok_or_else(|| "closed during auth".to_string())?.map_err(|e| e.to_string())?;
            if let Message::Text(t) = msg {
                let v: serde_json::Value = serde_json::from_str(t.as_str()).map_err(|e| e.to_string())?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                    if v.get("error").is_some() {
                        return Err("auth failed".to_string());
                    }
                    break;
                }
            }
        }
    }

    // multiplex: incoming (responses/notifications) and outgoing calls.
    loop {
        tokio::select! {
            incoming = conn.ws.next() => {
                let msg = match incoming {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(e.to_string()),
                    None => return Ok(()),
                };
                if let Message::Text(t) = msg {
                    let v: serde_json::Value = match serde_json::from_str(t.as_str()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
                        // response to a pending call
                        if let Some(sender) = conn.pending.remove(&id) {
                            let res = if let Some(err) = v.get("error") {
                                let reason = err.get("reason").or_else(|| err.get("message")).and_then(|x| x.as_str()).unwrap_or("");
                                Err(reason.to_string())
                            } else {
                                Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null))
                            };
                            let _ = sender.send(res);
                        }
                    } else if v.get("method").and_then(|x| x.as_str()) == Some("collection_update") {
                        // event notification -> wake event waiters
                        events.notify_waiters();
                    }
                }
            }
            cmd = rx.recv() => {
                let cmd = match cmd { Some(c) => c, None => return Ok(()) };
                let WsCmd::Call { method, params, reply } = cmd;
                let id = conn.next_id;
                conn.next_id += 1;
                conn.pending.insert(id, reply);
                let req = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
                if let Err(e) = conn.ws.send(Message::Text(req.to_string().into())).await {
                    if let Some(sender) = conn.pending.remove(&id) {
                        let _ = sender.send(Err(e.to_string()));
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl TrueNasApi for WsTrueNas {
    async fn system_info(&self) -> Result<SystemInfo, String> {
        let v = self.call("system.info", serde_json::json!([])).await?;
        Ok(SystemInfo {
            hostname: v["hostname"].as_str().unwrap_or("").to_string(),
            version: v["version"].as_str().unwrap_or("").to_string(),
        })
    }

    async fn snapshot_create(&self, dataset: &str, name: &str) -> Result<Snapshot, String> {
        let res = self
            .call("pool.snapshot.create", serde_json::json!([{ "dataset": dataset, "name": name }]))
            .await;
        match res {
            Ok(v) => Ok(Snapshot {
                id: v["id"].as_str().unwrap_or("").to_string(),
                name: name.to_string(),
            }),
            Err(e) if e.contains("already exists") => Ok(Snapshot { id: format!("{dataset}@{name}"), name: name.to_string() }),
            Err(e) => Err(e),
        }
    }

    async fn snapshot_list(&self, dataset: &str) -> Vec<Snapshot> {
        let filters = serde_json::json!([["dataset", "=", dataset]]);
        let rows = self.query("pool.snapshot.query", filters).await;
        rows.iter()
            .filter_map(|s| {
                let id = s["id"].as_str().unwrap_or("").to_string();
                let name = s["snapshot_name"]
                    .as_str()
                    .map(|n| n.to_string())
                    .or_else(|| id.rsplit_once('@').map(|(_, n)| n.to_string()))
                    .or_else(|| s["name"].as_str().map(|n| n.to_string()))?;
                Some(Snapshot { id, name })
            })
            .collect()
    }

    async fn snapshot_clone(&self, snapshot: &str, dataset_dst: &str) -> Result<(), String> {
        let res = self
            .call("pool.snapshot.clone", serde_json::json!([{ "snapshot": snapshot, "dataset_dst": dataset_dst }]))
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(e) if e.contains("already exists") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn snapshot_delete(&self, name: &str) -> Result<(), String> {
        match self.call("pool.snapshot.delete", serde_json::json!([name])).await {
            Ok(_) => Ok(()),
            Err(e) if e.contains("does not exist") || e.contains("not found") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn extent_create(&self, name: &str, disk: &str) -> Result<Extent, String> {
        // Stage 7 (capability layer): TrueNAS versions name the extent block-size
        // field differently ("blocksize" vs "logical_block_size"). Try each known
        // name, then omit it; a 422 schema mismatch falls through to the next
        // variant instead of failing the cycle.
        let mut last_err = String::new();
        for field in ["blocksize", "logical_block_size", ""] {
            let mut obj = serde_json::json!({ "name": name, "type": "DISK", "disk": disk });
            if !field.is_empty() {
                obj[field] = serde_json::json!(LB_SIZE);
            }
            match self.call("iscsi.extent.create", serde_json::json!([obj])).await {
                Ok(v) => {
                    return Ok(Extent {
                        id: v["id"].as_i64().unwrap_or(0),
                        name: name.to_string(),
                        disk: disk.to_string(),
                        serial: v["serial"].as_str().unwrap_or("").to_string(),
                        naa: v["naa"].as_str().unwrap_or("").to_string(),
                    });
                }
                Err(e) if e.contains("unique") || e.contains("already exists") => {
                    if let Some(ext) = self.extent_list().await.into_iter().find(|e| e.name.eq_ignore_ascii_case(name)) {
                        return Ok(ext);
                    }
                    return Err(e);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    async fn target_create(&self, name: &str) -> Result<Target, String> {
        let lname = name.to_lowercase();
        let res = self.call("iscsi.target.create", serde_json::json!([{ "name": lname }])).await;
        match res {
            Ok(v) => Ok(Target { id: v["id"].as_i64().unwrap_or(0), name: lname }),
            Err(e) if e.contains("unique") || e.contains("already exists") => {
                if let Some(t) = self.iscsi_target_list().await.into_iter().find(|t| t.name.eq_ignore_ascii_case(&lname)) {
                    return Ok(Target { id: t.id, name: lname });
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    async fn targetextent_create(&self, target: i64, extent: i64, lunid: i64) -> Result<TargetExtent, String> {
        let v = self
            .call(
                "iscsi.targetextent.create",
                serde_json::json!([{ "target": target, "extent": extent, "lunid": lunid }]),
            )
            .await?;
        Ok(TargetExtent { id: v["id"].as_i64().unwrap_or(0), target, extent, lunid })
    }

    async fn iscsi_target_list(&self) -> Vec<IscsiTarget> {
        let targets = self.query("iscsi.target.query", serde_json::json!([])).await;
        let extents = self.query("iscsi.extent.query", serde_json::json!([])).await;
        let tes = self.query("iscsi.targetextent.query", serde_json::json!([])).await;
        let mut out = Vec::new();
        for t in &targets {
            let tid = t["id"].as_i64().unwrap_or(0);
            let name = t["name"].as_str().unwrap_or("").to_string();
            let iqn = t["iqn"].as_str().or_else(|| t["subnqn"].as_str()).unwrap_or("").to_string();
            let te = tes.iter().find(|x| x["target"].as_i64() == Some(tid));
            let eid = te.and_then(|x| x["extent"].as_i64()).unwrap_or(0);
            let disk = extents
                .iter()
                .find(|e| e["id"].as_i64() == Some(eid))
                .and_then(|e| e["disk"].as_str())
                .unwrap_or("")
                .to_string();
            out.push(IscsiTarget { id: tid, name, iqn, extent_id: eid, extent_disk: disk });
        }
        out
    }

    async fn iscsi_initiator_list(&self) -> Vec<IscsiInitiator> {
        let rows = self.query("iscsi.initiator.query", serde_json::json!([])).await;
        rows.iter()
            .map(|x| IscsiInitiator {
                id: x["id"].as_i64().unwrap_or(0),
                initiators: x["initiators"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|i| i.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default(),
                comment: x["comment"].as_str().unwrap_or("").to_string(),
            })
            .collect()
    }

    async fn iscsi_online_targets(&self) -> Vec<String> {
        match self.call("iscsi.global.sessions", serde_json::json!([])).await {
            Ok(v) => v.as_array().map(|a| session_target_names(a)).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn iscsi_session_ips(&self) -> Vec<(String, String)> {
        match self.call("iscsi.global.sessions", serde_json::json!([])).await {
            Ok(v) => v.as_array().map(|a| session_target_ips(a)).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn dataset_list(&self, prefix: &str) -> Vec<String> {
        let filters = serde_json::json!([["id", "^", prefix]]);
        let rows = self.query("pool.dataset.query", filters).await;
        rows.iter()
            .filter_map(|d| d["id"].as_str().or_else(|| d["name"].as_str()).map(|s| s.to_string()))
            .collect()
    }

    async fn dataset_used_bytes(&self, dataset: &str) -> Option<u64> {
        let filters = serde_json::json!([["id", "=", dataset]]);
        let rows = self.query("pool.dataset.query", filters).await;
        rows.first().and_then(|d| {
            d["usedbydataset"]["parsed"].as_u64().or_else(|| d["used"]["parsed"].as_u64())
        })
    }

    async fn dataset_created_at(&self, dataset: &str) -> Option<u64> {
        let filters = serde_json::json!([["id", "=", dataset]]);
        let rows = self.query("pool.dataset.query", filters).await;
        rows.first().and_then(|d| epoch_from_dt(&d["creation"]))
    }

    async fn dataset_referenced(&self, dataset: &str) -> Option<u64> {
        let filters = serde_json::json!([["id", "=", dataset]]);
        let rows = self.query("pool.dataset.query", filters).await;
        rows.first().and_then(|d| {
            d["usedbydataset"]["parsed"].as_u64().or_else(|| d["used"]["parsed"].as_u64())
        })
    }

    async fn snapshot_props(&self, dataset: &str, snapshot: &str) -> Option<(u64, u64)> {
        let filters = serde_json::json!([["dataset", "=", dataset]]);
        let rows = self.query("pool.snapshot.query", filters).await;
        rows.iter()
            .find(|s| {
                let name = s["snapshot_name"]
                    .as_str()
                    .or_else(|| s["name"].as_str().and_then(|n| n.rsplit_once('@').map(|(_, n)| n)))
                    .or_else(|| s["id"].as_str().and_then(|n| n.rsplit_once('@').map(|(_, n)| n)));
                name.is_some_and(|n| n.eq_ignore_ascii_case(snapshot))
            })
            .and_then(|s| {
                let used = s["properties"]["used"]["parsed"].as_u64().or_else(|| s["used"]["parsed"].as_u64());
                let referenced = s["properties"]["referenced"]["parsed"].as_u64().or_else(|| s["referenced"]["parsed"].as_u64());
                Some((used?, referenced?))
            })
    }

    async fn pool_space(&self, pool: &str) -> Option<(u64, u64)> {
        let rows = self.query("pool.query", serde_json::json!([])).await;
        rows.iter()
            .find(|p| p["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(pool)))
            .and_then(|p| {
                let free = p["free"].as_u64()?;
                let size = p["size"].as_u64()?;
                Some((free, size))
            })
    }

    async fn extent_list(&self) -> Vec<Extent> {
        let rows = self.query("iscsi.extent.query", serde_json::json!([])).await;
        rows.iter()
            .map(|e| Extent {
                id: e["id"].as_i64().unwrap_or(0),
                name: e["name"].as_str().unwrap_or("").to_string(),
                disk: e["disk"].as_str().unwrap_or("").to_string(),
                serial: e["serial"].as_str().unwrap_or("").to_string(),
                naa: e["naa"].as_str().unwrap_or("").to_string(),
            })
            .collect()
    }

    async fn dataset_delete(&self, name: &str) -> Result<(), String> {
        match self.call("pool.dataset.delete", serde_json::json!([name])).await {
            Ok(_) => Ok(()),
            Err(e) if e.contains("does not exist") || e.contains("not found") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn extent_update_disk(&self, extent_id: i64, disk: &str) -> Result<(), String> {
        // Stage 7 (capability layer): retry the block-size field under its known
        // names across TrueNAS versions; a 422 schema mismatch falls through.
        let mut last_err = String::new();
        for field in ["blocksize", "logical_block_size", ""] {
            let mut obj = serde_json::json!({ "disk": disk });
            if !field.is_empty() {
                obj[field] = serde_json::json!(LB_SIZE);
            }
            // two positional args: the extent id and the update object.
            match self.call("iscsi.extent.update", serde_json::json!([extent_id, obj])).await {
                Ok(_) => return Ok(()),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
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

    #[test]
    fn parse_http_date_parses_imf_fixdate() {
        let a = parse_http_date("Wed, 31 Dec 2026 23:00:00 GMT").unwrap();
        let b = parse_http_date("31 Dec 2026 23:00:00 GMT").unwrap();
        assert_eq!(a, b, "weekday prefix is optional");
        let y2026 = parse_http_date("Thu, 01 Jan 2026 00:00:00 GMT").unwrap();
        let y2027 = parse_http_date("Fri, 01 Jan 2027 00:00:00 GMT").unwrap();
        assert!(a > y2026 && a < y2027, "date ordering");
        assert!(parse_http_date("garbage").is_none());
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

    #[tokio::test]
    async fn reqwest_system_info_parses_response() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/api/v2.0/system/info"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"hostname": "truenas", "version": "25.10.1"})),
            )
            .mount(&mock)
            .await;
        let api = ReqwestTrueNas::new(&mock.uri(), "test-key");
        let info = api.system_info().await.unwrap();
        assert_eq!(info.hostname, "truenas");
        assert_eq!(info.version, "25.10.1");
    }
}
