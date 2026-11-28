use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// [napcat]
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NapcatConfig {
    /// 关闭时只通过控制通道与非 QQ monitor 唤醒 agent。
    pub enabled: bool,
    pub url: String,
}

impl Default for NapcatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            url: "ws://127.0.0.1:3001".to_owned(),
        }
    }
}
