//! 手机验证码登录：发验证码 → 填码确认，按网盘分发。
//!
//! 发码返回的会话（JSON）由前端原样传回确认接口，里面带 `provider`，防止和别的网盘混用。
//! 目前有迅雷和光鸭云盘；其他网盘接入时在这里加分支，前端和命令不用改。

use serde_json::{Value, json};

use super::DriveKind;
use crate::error::{AppError, Result};
use crate::secrets::Credentials;

pub async fn send(http: &reqwest::Client, kind: DriveKind, mobile: &str, captcha: &str) -> Result<Value> {
    let mobile = mobile.trim();
    if mobile.is_empty() {
        return Err(AppError::Invalid("请填写手机号".into()));
    }
    let mut state = match kind {
        DriveKind::Xunlei => serde_json::to_value(super::xunlei::send_sms(http, mobile).await?)?,
        DriveKind::Guangya => serde_json::to_value(super::guangya::send_sms(http, mobile).await?)?,
        // 123 的发码被阿里云验证码拦着，凭据由前端渲染官方验证码组件后回传；
        // 发码响应的 Timestamp 是登录时必须带上的票据
        DriveKind::Pan123 => {
            if captcha.is_empty() {
                return Err(AppError::Invalid("请先完成滑块验证再发送验证码".into()));
            }
            let data = super::pan123::send_sms_code(http, mobile, captcha).await?;
            let raw = data.get("Timestamp").or_else(|| data.get("timestamp"));
            let timestamp = match raw {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            json!({ "passport": mobile, "timestamp": timestamp })
        }
        // 天翼的短信走 logbox 网关（RSA 加密手机号），会话里带上登录链上下文
        DriveKind::Tianyi => super::tianyi::send_sms_code(http, mobile).await?,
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
        // 会话里带了手机号和发码票据（123 的登录直接 sign_in，不经过校验接口）
        DriveKind::Pan123 => {
            let phone = state.get("passport").and_then(Value::as_str).unwrap_or_default();
            if phone.is_empty() {
                return Err(AppError::Invalid("验证码会话已过期，请重新发送验证码".into()));
            }
            let timestamp = state.get("timestamp").and_then(Value::as_str).unwrap_or_default();
            super::pan123::sms_login(http, phone, code, timestamp).await
        }
        // 天翼：验证码随 loginSubmit 提交，回跳链拿 .189.cn 会话 Cookie
        DriveKind::Tianyi => {
            let phone = state.get("phone").and_then(Value::as_str).unwrap_or_default();
            if phone.is_empty() {
                return Err(AppError::Invalid("验证码会话已过期，请重新发送验证码".into()));
            }
            super::tianyi::verify_sms(http, state, code).await
        }
        _ => Err(AppError::Unsupported("该网盘的短信登录")),
    }
}
