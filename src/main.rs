use axum::{
    extract::State,
    response::{Html, IntoResponse},
    routing::get,
    Json, Router,
};
use clonesvc::config::Config;
use clonesvc::engine::{cleanup_unused, run_cycle, PcState};
use clonesvc::truenas::ReqwestTrueNas;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use tracing::info;

type AppState = Arc<RwLock<Config>>;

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
    let initial_pcs: Vec<PcState> = cfg
        .pcs
        .iter()
        .map(|p| PcState { name: p.name.clone(), current_version: None })
        .collect();

    tokio::spawn(async move {
        let api = ReqwestTrueNas::new(&host, &key);
        let mut pc_states = initial_pcs; // локально задаче — разделение общего состояния не нужно
        loop {
            let (cfg_snap, interval) = {
                let c = st.read().await;
                (c.clone(), c.interval_minutes)
            };
            let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
            let snap_name = format!("snp-{ts}");
            match run_cycle(&api, &cfg_snap, &snap_name).await {
                Ok(res) => {
                    info!("cycle ok: snapshot={} cloned_pcs={}", res.snapshot_name, res.cloned_pcs);
                    for p in pc_states.iter_mut() {
                        p.current_version = Some(snap_name.clone());
                    }
                    match cleanup_unused(&api, &cfg_snap.source_zvol, &pc_states).await {
                        Ok(del) => info!("cleanup: deleted {} old snapshots", del.len()),
                        Err(e) => tracing::warn!("cleanup failed: {e}"),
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