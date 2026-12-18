//! 發送端保存的資料：本機設備 ID 與各台電視發的配對 Token（規格書 3.2）。
//!
//! 存在 `%APPDATA%\TVLinkIn\sender.json`。電視認得 Token 時就不必再按允許或輸入 PIN。

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub device_id: String,
    /// 電視的設備 ID → Token。
    #[serde(default)]
    pub tokens: HashMap<String, String>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Store {
    /// 讀取設定檔；不存在或壞掉時建立新的設備 ID。
    pub fn load() -> Self {
        let path = default_path();
        let mut store = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Store>(&b).ok())
            .unwrap_or_default();
        store.path = path;
        if store.device_id.is_empty() {
            store.device_id = uuid::Uuid::new_v4().to_string();
            store.save();
        }
        store
    }

    pub fn token(&self, receiver_id: &str) -> Option<String> {
        self.tokens.get(receiver_id).cloned()
    }

    pub fn set_token(&mut self, receiver_id: &str, token: Option<String>) {
        let changed = match token {
            Some(t) => self.tokens.insert(receiver_id.to_string(), t.clone()) != Some(t),
            None => self.tokens.remove(receiver_id).is_some(),
        };
        if changed {
            self.save();
        }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_vec_pretty(self) {
            Ok(bytes) => {
                if let Err(e) = std::fs::write(path, bytes) {
                    tracing::warn!("cannot save {}: {e}", path.display());
                }
            }
            Err(e) => tracing::warn!("cannot encode settings: {e}"),
        }
    }

    #[cfg(test)]
    fn at(path: PathBuf) -> Self {
        let mut s: Store = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        s.path = Some(path);
        s
    }
}

fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("TVLinkIn").join("sender.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_persist() {
        let dir = std::env::temp_dir().join(format!("tvlinkin-store-{}", uuid::Uuid::new_v4()));
        let path = dir.join("sender.json");
        let mut s = Store::at(path.clone());
        s.device_id = "pc".into();
        s.set_token("tv-1", Some("abc".into()));
        let s2 = Store::at(path.clone());
        assert_eq!(s2.device_id, "pc");
        assert_eq!(s2.token("tv-1").as_deref(), Some("abc"));
        let mut s3 = Store::at(path.clone());
        s3.set_token("tv-1", None);
        assert_eq!(Store::at(path).token("tv-1"), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
