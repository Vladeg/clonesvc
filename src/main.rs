use axum::{
    extract::State,
    response::{Html, IntoResponse},
    routing::get,
    Json, Router,
};
use clonesvc::config::Config;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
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
    let state: AppState = Arc::new(RwLock::new(cfg));

    // цикл-планировщик (заглушка): раз в interval_minutes логирует состояние.
    // реальный цикл клонов через TrueNAS API — следующий stage.
    let st = state.clone();
    tokio::spawn(async move {
        loop {
            let (src, iv, n) = {
                let c = st.read().await;
                (c.source_zvol.clone(), c.interval_minutes, c.pcs.len())
            };
            info!("cycle: source={src} interval={iv}min pcs={n}");
            tokio::time::sleep(std::time::Duration::from_secs(iv.max(1) as u64 * 60)).await;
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