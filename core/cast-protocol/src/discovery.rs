//! 區域網路自動探索（規格書 3.1）。

use std::collections::HashMap;

/// mDNS / DNS-SD 服務類型。
pub const SERVICE_TYPE: &str = "_lancast._tcp.local.";

/// 廣播於 TXT Record 的設備資訊。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTxt {
    /// 設備唯一識別碼（UUID）。
    pub id: String,
    /// 顯示名稱，例如「客廳 Android TV」。
    pub name: String,
    /// 協定版本號。
    pub ver: u32,
    /// 支援的硬解格式，例如 `["h264", "hevc", "opus", "aac"]`。
    pub codecs: Vec<String>,
    /// 最高支援解析度，例如 `3840x2160@60`。
    pub max_res: String,
}

impl DeviceTxt {
    /// 轉成 TXT Record 的 key/value。
    pub fn to_properties(&self) -> Vec<(String, String)> {
        vec![
            ("id".into(), self.id.clone()),
            ("name".into(), self.name.clone()),
            ("ver".into(), self.ver.to_string()),
            ("codecs".into(), self.codecs.join(",")),
            ("max_res".into(), self.max_res.clone()),
        ]
    }

    /// 從 TXT Record 解析；缺少 `id` 時回傳 `None`。
    pub fn from_properties(props: &HashMap<String, String>) -> Option<Self> {
        let id = props.get("id")?.clone();
        Some(Self {
            name: props.get("name").cloned().unwrap_or_else(|| id.clone()),
            id,
            ver: props.get("ver").and_then(|v| v.parse().ok()).unwrap_or(0),
            codecs: props
                .get("codecs")
                .map(|c| {
                    c.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            max_res: props.get("max_res").cloned().unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_roundtrip() {
        let txt = DeviceTxt {
            id: "abc".into(),
            name: "客廳 Android TV".into(),
            ver: 1,
            codecs: vec!["h264".into(), "hevc".into()],
            max_res: "3840x2160@60".into(),
        };
        let map: HashMap<_, _> = txt.to_properties().into_iter().collect();
        assert_eq!(DeviceTxt::from_properties(&map), Some(txt));
    }

    #[test]
    fn txt_requires_id() {
        assert_eq!(DeviceTxt::from_properties(&HashMap::new()), None);
    }
}
