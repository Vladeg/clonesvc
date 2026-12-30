use axum::{
    extract::State,
    response::{Html, IntoResponse},
    routing::get,
    Json, Router,
};
use clonesvc::config::Config;
use clonesvc::engine::{
    cleanup_unused, cleanup_unused_clones, discover_pcs, discover_targets, ensure_targets,
    run_cycle, PcState,
};
use clonesvc::truenas::{ReqwestTrueNas, TrueNasApi};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

type AppState = Arc<RwLock<Config>>;

fn state_path() -> PathBuf {
    std::env::var("STATE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "/app/data/state.json".into())
}

fn read_version(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["version"].as_u64())
        .unwrap_or(0)
}

fn write_version(path: &Path, version: u64) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, serde_json::json!({ "version": version }).to_string());
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let config_path = std::env::var("CONFIG_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| "config.json".into());

    let cfg = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("config load failed: {e}; using defaults");
            Config::default()
        }
    };
    let port = cfg.port;
    let state: AppState = Arc::new(RwLock::new(cfg.clone()));

    // Цикл-планировщик: по интервалу — снапшот мастера, клон + iSCSI-цепочка на
    // каждый ПК, очистка старых снапшотов по использованию. Идемпотентен.
    // Ошибки (TrueNAS недоступен) логируются, службу не роняют.
    let st = state.clone();
    let host = cfg.truenas_host.clone();
    let key = cfg.truenas_api_key.clone();

    tokio::spawn(async move {
        let api = ReqwestTrueNas::new(&host, &key);
        let mut pc_states: Vec<PcState> = Vec::new();
        loop {
            let (source, interval, cleanup, exclude) = {
                let c = st.read().await;
                (
                    c.source_zvol.clone(),
                    c.interval_minutes,
                    c.cleanup_enabled,
                    c.exclude_targets.clone(),
                )
            };
            let all_targets = discover_targets(&api).await;
            let targets: Vec<_> = all_targets
                .iter()
                .filter(|t| {
                    // skip the master target: its extent points directly at the source zvol
                    // (a clone target's extent points at a cln-* / *_Clone instead).
                    let disk = t.extent_disk.trim_start_matches("zvol/");
                    !disk.eq_ignore_ascii_case(&source)
                        && !exclude.iter().any(|e| e.eq_ignore_ascii_case(&t.name))
                })
                .cloned()
                .collect();
            let pcs: Vec<String> = discover_pcs(&api)
                .await
                .into_iter()
                .filter(|p| !exclude.iter().any(|e| e.eq_ignore_ascii_case(p)))
                .collect();
            if targets.is_empty() && pcs.is_empty() {
                tracing::warn!("no iSCSI targets and no initiators; skipping cycle");
                tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)).await;
                continue;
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
            // applying the same master/exclude filter so the master is not cloned.
            let targets: Vec<_> = discover_targets(&api)
                .await
                .into_iter()
                .filter(|t| {
                    let disk = t.extent_disk.trim_start_matches("zvol/");
                    !disk.eq_ignore_ascii_case(&source)
                        && !exclude.iter().any(|e| e.eq_ignore_ascii_case(&t.name))
                })
                .collect();
            match run_cycle(&api, &source, &targets, &snap_name).await {
                Ok(res) => {
                    info!("cycle ok: snapshot={} cloned_pcs={}", res.snapshot_name, res.cloned_pcs);
                    write_version(&sp, version);
                    pc_states.clear();
                    for t in &targets {
                        pc_states.push(PcState { name: t.name.clone(), current_version: Some(snap_name.clone()) });
                    }
                    if cleanup {
                        match cleanup_unused(&api, &source, &pc_states).await {
                            Ok(del) => info!("cleanup snapshots: deleted {} old", del.len()),
                            Err(e) => tracing::warn!("cleanup snapshots failed: {e}"),
                        }
                        match cleanup_unused_clones(&api, "Games/cln-", &version.to_string()).await {
                            Ok(del) => info!("cleanup clones: deleted {} unused", del.len()),
                            Err(e) => tracing::warn!("cleanup clones failed: {e}"),
                        }
                    }
                }
                Err(e) => tracing::warn!("cycle failed (TrueNAS недоступен?): {e}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval.max(1) as u64 * 60)).await;
        }
    });

    let app = Router::new()
        .route("/", get(dashboard))
        .route("/health", get(health))
        .route("/api/config", get(get_config))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    info!("listening on {addr}");
    axum::serve(listener, app).await.unwrap();
}

async fn dashboard() -> Html<&'static str> {
    Html(r#"<!doctype html><html lang="ru"><head><meta charset="utf-8"><title>Clone Service</title></head>
<body style="font-family:sans-serif;margin:2rem;max-width:720px">
<h1>Clone Service — тестовая версия</h1>
<p>Служба автоклонов (замена ClubFoundry, без облака).</p>
<ul>
<li><a href="/health">/health</a> — версия и статус</li>
<li><a href="/api/config">/api/config</a> — текущий конфиг</li>
</ul>
<p>Дашборд и страница настроек — следующий шаг.</p>
</body></html>"#)
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let c = state.read().await;
    Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "status": "ok",
        "source_zvol": c.source_zvol,
        "interval_minutes": c.interval_minutes,
        "pcs": c.pcs.len()
    }))
}

async fn get_config(State(state): State<AppState>) -> Json<Config> {
    let mut c = state.read().await.clone();
    if !c.truenas_api_key.is_empty() {
        c.truenas_api_key = "********".to_string();
    }
    Json(c)
}