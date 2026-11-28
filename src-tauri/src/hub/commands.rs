//! 集中盘页面用的命令

use std::sync::Arc;

use tauri::State;

use super::{Hub, HubConfig, HubKeys, HubStatus, Role};
use crate::error::Result;

type HubState<'a> = State<'a, Arc<Hub>>;

#[tauri::command]
pub fn hub_config(hub: HubState<'_>) -> HubConfig {
    hub.config()
}

#[tauri::command]
pub async fn hub_save(hub: HubState<'_>, config: HubConfig) -> Result<HubConfig> {
    hub.save(config).await
}

#[tauri::command]
pub fn hub_keys(hub: HubState<'_>) -> HubKeys {
    hub.keys()
}

#[tauri::command]
pub fn hub_reset_key(hub: HubState<'_>, role: Role) -> Result<HubKeys> {
    hub.reset_key(role)
}

#[tauri::command]
pub async fn hub_start(hub: HubState<'_>) -> Result<HubStatus> {
    let result = hub.start().await;
    if let Err(e) = &result {
        eprintln!("[allpan] hub_start 失败：{e}");
    }
    result
}

#[tauri::command]
pub fn hub_stop(hub: HubState<'_>) -> HubStatus {
    hub.stop()
}

#[tauri::command]
pub fn hub_status(hub: HubState<'_>) -> HubStatus {
    hub.status()
}

/// AI 接入页面展示的 MCP 工具、提示词和资源
#[tauri::command]
pub fn hub_mcp_catalog() -> serde_json::Value {
    super::mcp::catalog()
}
