//! 手机验证码登录：发验证码 → 填码确认，按网盘分发。
//!
//! 发码返回的会话（JSON）由前端原样传回确认接口，里面带 `provider`，防止和别的网盘混用。
//! 目前有迅雷和光鸭云盘；其他网盘接入时在这里加分支，前端和命令不用改。

use serde_json::{Value, json};

use super::DriveKind;
use crate::error::{AppError, Result};
use crate::secrets::Credentials;

pub async fn send(http: &reqwest::Client, kind: DriveKind, mobile: &str) -> Result<Value> {
    let mobile = mobile.trim();
    if mobile.is_empty() {
        return Err(AppError::Invalid("请填写手机号".into()));
    }
    let mut state = match kind {
        DriveKind::Xunlei => serde_json::to_value(super::xunlei::send_sms(http, mobile).await?)?,
        DriveKind::Guangya => serde_json::to_value(super::guangya::send_sms(http, mobile).await?)?,
        _ => return Err(AppError::Unsupported("该网盘的短信登录")),
    };
    let Value::Object(map) = &mut state else {
        return Err(AppError::Internal("短信登录会话格式错误".into()));
    };
    map.insert("provider".into(), json!(kind.as_str()));
    Ok(state)
}

/// 验证码确认，返回要保存的账号凭据
pub async fn verify(http: &reqwest::Client, kind: DriveKind, state: &Value, code: &str) -> Result<Credentials> {
    let provider = state.get("provider").and_then(Value::as_str).unwrap_or_default();
    if provider != kind.as_str() {
        return Err(AppError::Invalid("验证码会话和网盘类型不匹配，请重新发送验证码".into()));
    }
    match kind {
        DriveKind::Xunlei => super::xunlei::verify_sms(http, state, code).await,
        DriveKind::Guangya => super::guangya::verify_sms(http, state, code).await,
        _ => Err(AppError::Unsupported("该网盘的短信登录")),
    }
}
