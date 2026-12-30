use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Pc {
    pub name: String,
    pub iqn: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    pub source_zvol: String,
    pub interval_minutes: u32,
    pub truenas_host: String,
    pub truenas_api_key: String,
    pub port: u16,
    #[serde(default)]
    pub pcs: Vec<Pc>,
    pub auto_update: bool,
    #[serde(default)]
    pub update_window: Option<String>,
    /// Автоматически удалять старые снапшоты/клоны, которые ни один ПК не использует.
    /// По умолчанию выключено — старые_objects остаются, пока не удалены вручную.
    pub cleanup_enabled: bool,
    /// ПК, которые служба обслуживает (создаёт таргеты/клоны). Пустой список =
    /// обслуживать все обнаруженные (кроме эталона). Заполняется галочками в веб-морде.
    #[serde(default)]
    pub managed_pcs: Vec<String>,
    /// ClubFoundry cleanup buffer: minutes a clone is kept even when unreferenced,
    /// so a rollback inside the window is possible. 0 disables the buffer.
    #[serde(default = "default_cleanup_buffer_minutes")]
    pub cleanup_buffer_minutes: u64,
}

fn default_cleanup_buffer_minutes() -> u64 {
    30
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source_zvol: "Games/zvolnew".to_string(),
            interval_minutes: 360,
            truenas_host: "http://localhost".to_string(),
            truenas_api_key: String::new(),
            port: 3000,
            pcs: Vec::new(),
            auto_update: true,
            update_window: Some("00:00-05:00".to_string()),
            cleanup_enabled: true,
            managed_pcs: Vec::new(),
            cleanup_buffer_minutes: default_cleanup_buffer_minutes(),
        }
    }
}

impl Config {
    /// Загрузка: если файл есть и валиден — он источник истины; если нет или не
    /// парсится — дефолты из env. API-ключ всегда из env (секрет, в файл не пишется).
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut cfg;
        let mut from_file = false;
        if path.exists() {
            let parsed = std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|d| serde_json::from_str::<Config>(&d).map_err(|e| e.to_string()));
            match parsed {
                Ok(c) => {
                    cfg = c;
                    from_file = true;
                }
                Err(e) => {
                    tracing::warn!("config parse failed: {e}; using defaults + env");
                    cfg = Config::default();
                }
            }
        } else {
            cfg = Config::default();
        }
        if !from_file {
            if let Ok(v) = std::env::var("SOURCE_ZVOL") {
                cfg.source_zvol = v;
            }
            if let Ok(v) = std::env::var("TRUENAS_HOST") {
                cfg.truenas_host = v;
            }
            if let Ok(v) = std::env::var("PORT") {
                if let Ok(p) = v.parse() {
                    cfg.port = p;
                }
            }
            if let Ok(v) = std::env::var("INTERVAL_MINUTES") {
                if let Ok(i) = v.parse() {
                    cfg.interval_minutes = i;
                }
            }
            if let Ok(v) = std::env::var("CLEANUP_ENABLED") {
                cfg.cleanup_enabled = v.eq_ignore_ascii_case("true") || v == "1";
            }
        }
        if let Ok(v) = std::env::var("TRUENAS_API_KEY") {
            cfg.truenas_api_key = v;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let data = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, data).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.interval_minutes == 0 {
            return Err("interval_minutes must be >= 1".to_string());
        }
        if self.source_zvol.trim().is_empty() {
            return Err("source_zvol must not be empty".to_string());
        }
        if self.port == 0 {
            return Err("port must be >= 1".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_sane() {
        let c = Config::default();
        assert_eq!(c.interval_minutes, 360);
        assert_eq!(c.port, 3000);
        assert!(!c.source_zvol.is_empty());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_interval() {
        let c = Config { interval_minutes: 0, ..Config::default() };
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_rejects_empty_source() {
        let c = Config { source_zvol: "   ".to_string(), ..Config::default() };
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_port() {
        let c = Config { port: 0, ..Config::default() };
        assert!(c.validate().is_err());
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join("clonesvc_rt");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let mut c = Config {
            source_zvol: "Games/test".to_string(),
            interval_minutes: 120,
            ..Config::default()
        };
        c.pcs
            .push(Pc { name: "pc1".to_string(), iqn: "iqn.test.pc1".to_string() });
        c.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.source_zvol, "Games/test");
        assert_eq!(loaded.interval_minutes, 120);
        assert_eq!(loaded.pcs.len(), 1);
        assert_eq!(loaded.pcs[0].name, "pc1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_roundtrip() {
        let c = Config { truenas_api_key: "secret".to_string(), ..Config::default() };
        let s = serde_json::to_string(&c).unwrap();
        let d: Config = serde_json::from_str(&s).unwrap();
        assert_eq!(d, c);
    }
}