//! 阿里云盘扫码登录（网页版 passport 接口）。
//!
//! 流程：generate 拿到二维码内容和 (t, ck)，前端展示二维码并定时调用 query 查询状态；
//! 用户在 App 上确认后，query 返回的 bizExt 里带有网页端的 refresh token。
//! token 只在 Rust 端流转，直接用于添加账号，不返回给前端。

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use qrcode::QrCode;
use qrcode::render::svg;
use reqwest::{Client, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AppError, Result};

const PASSPORT: &str = "https://passport.alipan.com/newlogin/qrcode";
const COMMON_QUERY: [(&str, &str); 3] = [("appName", "aliyun_drive"), ("fromSite", "52"), ("_bx-v", "2.2.3")];

/// 一次扫码会话，前端轮询时原样传回 t 和 ck
#[derive(Serialize)]
pub struct QrSession {
    pub t: u64,
    pub ck: String,
    /// 二维码图片（SVG 文本）
    pub svg: String,
}

pub enum QrStatus {
    Waiting,
    Scanned,
    Expired,
    Canceled,
    /// 携带 refresh token
    Confirmed(String),
}

#[derive(Deserialize)]
struct Envelope {
    content: Content,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Generated {
    t: u64,
    ck: String,
    code_content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Queried {
    qr_code_status: Option<String>,
    biz_ext: Option<String>,
}

async fn request<T: DeserializeOwned>(req: RequestBuilder) -> Result<T> {
    let envelope: Envelope = req.send().await?.error_for_status()?.json().await?;
    if !envelope.content.success {
        return Err(AppError::Api("扫码登录接口返回失败".into()));
    }
    Ok(serde_json::from_value(envelope.content.data)?)
}

pub async fn start(http: &Client) -> Result<QrSession> {
    let data: Generated = request(
        http.get(format!("{PASSPORT}/generate.do"))
            .query(&COMMON_QUERY)
            .query(&[("appEntrance", "web"), ("isMobile", "false"), ("lang", "zh_CN"), ("returnUrl", ""), ("bizParams", "")]),
    )
    .await?;
    let svg = QrCode::new(data.code_content.as_bytes())
        .map_err(|e| AppError::Internal(format!("生成二维码失败：{e}")))?
        .render::<svg::Color>()
        .min_dimensions(200, 200)
        .build();
    Ok(QrSession { t: data.t, ck: data.ck, svg })
}

pub async fn poll(http: &Client, t: u64, ck: &str) -> Result<QrStatus> {
    let t = t.to_string();
    let form = [
        ("t", t.as_str()),
        ("ck", ck),
        ("appName", "aliyun_drive"),
        ("appEntrance", "web"),
        ("isMobile", "false"),
        ("lang", "zh_CN"),
        ("returnUrl", ""),
        ("fromSite", "52"),
        ("bizParams", ""),
        ("navlanguage", "zh-CN"),
        ("navPlatform", "Win32"),
    ];
    let data: Queried =
        request(http.post(format!("{PASSPORT}/query.do")).query(&COMMON_QUERY).form(&form)).await?;
    // 接口原文拼写就是 SCANED
    match data.qr_code_status.as_deref() {
        Some("NEW") => Ok(QrStatus::Waiting),
        Some("SCANED") => Ok(QrStatus::Scanned),
        Some("EXPIRED") => Ok(QrStatus::Expired),
        Some("CANCELED") => Ok(QrStatus::Canceled),
        Some("CONFIRMED") => {
            let biz_ext = data.biz_ext.ok_or_else(|| AppError::Api("扫码结果中没有登录信息".into()))?;
            Ok(QrStatus::Confirmed(refresh_token_from(&biz_ext)?))
        }
        other => Err(AppError::Api(format!("未知的二维码状态：{}", other.unwrap_or("空")))),
    }
}

/// bizExt 是 base64 编码的 JSON，refresh token 在 pds_login_result.refreshToken。
/// 里面的昵称等中文不一定是 UTF-8，所以按字节查找字段，不整体解码。
fn refresh_token_from(biz_ext: &str) -> Result<String> {
    const KEY: &[u8] = b"\"refreshToken\":\"";
    let malformed = || AppError::Api("扫码结果格式无法识别".into());
    let bytes = STANDARD.decode(biz_ext.trim()).map_err(|_| malformed())?;
    let start = bytes.windows(KEY.len()).position(|w| w == KEY).ok_or_else(malformed)? + KEY.len();
    let len = bytes[start..].iter().position(|&b| b == b'"').ok_or_else(malformed)?;
    let token = std::str::from_utf8(&bytes[start..start + len]).map_err(|_| malformed())?;
    if token.is_empty() {
        return Err(malformed());
    }
    Ok(token.to_owned())
}
