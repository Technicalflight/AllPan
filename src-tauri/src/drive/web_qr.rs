//! 115 / 百度网盘 / 夸克网盘 / 123 / 天翼 / 迅雷的扫码登录。
//!
//! 各家的流程都是「生成二维码 → 轮询状态 → 换凭据」：
//! - 115：qrcodeapi 拿 uid/time/sign → 长轮询 status → passportapi 用 uid 换 UID/CID/SEID/KID。
//!   app 固定 alipaymini（p115client 的默认推荐：web 类型会踢掉浏览器会话且易触发风控）。
//! - 百度：passport getqrcode 拿 sign 和二维码图片 → channel/unicast 长轮询拿到 v →
//!   qrbdusslogin 换 BDUSS/STOKEN Cookie（二维码是官方 PNG，原样转发给前端展示）。
//! - 夸克：uop CAS 拿 token（二维码是 su.quark.cn 深链）→ 轮询拿 service_ticket →
//!   依次访问 pan.quark.cn 换 Cookie（必须拿到 __puus/__pus 才算有效）。
//! - 迅雷：标准 OAuth 设备码流（官方登录页 xluser SDK 同款）——device/code 拿设备码，
//!   短链 short_uri_complete 做二维码内容；轮询 /v1/auth/token 的设备码 grant，
//!   4050 等待扫码、4051 已扫码待确认，确认后拿 web 通道 access/refresh token。
//!
//! 凭据只在本模块组装成 cookie 字符串交给账号管理，不写日志。

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use std::time::Duration;

use crate::error::{AppError, Result};

const QR_115: &str = "https://qrcodeapi.115.com";
const PASSPORT_115: &str = "https://passportapi.115.com";
const PASSPORT_BAIDU: &str = "https://passport.baidu.com";
const UOP_QUARK: &str = "https://uop.quark.cn";
const PAN_QUARK: &str = "https://pan.quark.cn";

/// 115 支持的登录客户端类型；alipaymini 最不容易和已有会话互踢
const APP_115: &str = "alipaymini";
/// 夸克 CAS 的 web 登录应用 ID
const QUARK_CLIENT_ID: &str = "532";
/// 夸克二维码深链的展示参数（官方网页登录页同款）
const QUARK_BIZ: &str = "S%3Acustom%7COPT%3ASAREA%400%7COPT%3AIMMERSIVE%401%7COPT%3ABACK_BTN_STYLE%400";
const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// 一次扫码会话：图片（SVG/PNG 的 data URI）+ 轮询时要回传的状态
#[derive(serde::Serialize)]
pub struct Session {
    /// <img> 可直接用的 data URI
    pub image: String,
    /// 轮询状态所需的信息（格式随网盘而异）
    pub state: Value,
}

pub enum Outcome {
    Waiting,
    Scanned,
    Expired,
    Canceled,
    /// 凭据键值表（cookie 字符串或 token 等，随网盘而异）
    Confirmed(Value),
}

fn svg_of(content: &str) -> Result<String> {
    let svg = qrcode::QrCode::new(content.as_bytes())
        .map_err(|e| AppError::Internal(format!("生成二维码失败：{e}")))?
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(200, 200)
        .build();
    // SVG 里的 fill="#fff" 直接放进 data URL 时，`#` 会被当成片段标识，后面的内容全被截掉、图片显示不出来，
    // 所以用 base64 编码
    Ok(format!("data:image/svg+xml;base64,{}", STANDARD.encode(svg)))
}

/// 115 的 `data.qrcode` 缺省时用 uid 拼 fallback 内容
fn image_115(qrcode: &str, uid: &str) -> Result<String> {
    let content = if qrcode.is_empty() { format!("https://115.com/scan/dg-{uid}") } else { qrcode.to_owned() };
    svg_of(&content)
}

fn get(http: &reqwest::Client, url: String) -> reqwest::RequestBuilder {
    http.get(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, "https://pan.quark.cn/")
}

/// 收集响应里所有 Set-Cookie 的名值对
fn collect_cookies(response: &reqwest::Response) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for value in response.headers().get_all(reqwest::header::SET_COOKIE) {
        let Some(line) = value.to_str().ok() else { continue };
        let pair = line.split(';').next().unwrap_or_default();
        if let Some((name, val)) = pair.split_once('=') {
            out.push((name.trim().to_owned(), val.trim().to_owned()));
        }
    }
    out
}

fn cookie_line(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

/// 十六进制随机串（大写）
fn random_hex_upper(len: usize) -> String {
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).expect("系统随机源不可用");
    buf.iter().map(|b| format!("{b:02X}")).collect()
}

/// 十六进制随机串（小写，迅雷设备指纹的格式）
fn random_hex(len: usize) -> String {
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).expect("系统随机源不可用");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub async fn start(http: &reqwest::Client, kind: super::DriveKind) -> Result<Session> {
    match kind {
        super::DriveKind::Pan115 => start_115(http).await,
        super::DriveKind::Baidu => start_baidu(http).await,
        super::DriveKind::Quark => start_quark(http).await,
        super::DriveKind::Uc => start_uc(http).await,
        super::DriveKind::Pan123 => start_pan123(http).await,
        super::DriveKind::Tianyi => start_tianyi(http).await,
        super::DriveKind::Xunlei => start_xunlei(http).await,
        _ => Err(AppError::Unsupported("该网盘的扫码登录")),
    }
}

/// 相对 Location 补全成绝对地址（web_qr 内部用）
fn resolve_qr_url(base: &str, location: &str) -> String {
    if location.starts_with("https://") || location.starts_with("http://") {
        location.to_owned()
    } else {
        let origin = base.split('/').take(3).collect::<Vec<_>>().join("/");
        if location.starts_with('/') {
            format!("{origin}{location}")
        } else {
            format!("{origin}/{location}")
        }
    }
}

fn url_query_pairs(url: &str) -> std::collections::BTreeMap<String, String> {
    url.split_once('?')
        .map(|(_, query)| {
            std::collections::BTreeMap::from_iter(
                query.split('&').filter_map(|pair| pair.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned()))),
            )
        })
        .unwrap_or_default()
}

pub async fn poll(http: &reqwest::Client, kind: super::DriveKind, state: &Value) -> Result<Outcome> {
    let provider = state.get("provider").and_then(Value::as_str).unwrap_or_default();
    if provider != kind.as_str() {
        return Err(AppError::Invalid("扫码会话和网盘类型不匹配，请重新扫码".into()));
    }
    match kind {
        super::DriveKind::Pan115 => poll_115(http, state).await,
        super::DriveKind::Baidu => poll_baidu(http, state).await,
        super::DriveKind::Quark => poll_quark(http, state).await,
        super::DriveKind::Uc => poll_uc(http, state).await,
        super::DriveKind::Pan123 => poll_pan123(http, state).await,
        super::DriveKind::Tianyi => poll_tianyi(http, state).await,
        super::DriveKind::Xunlei => poll_xunlei(http, state).await,
        _ => Err(AppError::Unsupported("该网盘的扫码登录")),
    }
}

// ---------- 115 ----------

/// 115 接口的外层结构。`state` 实际返回的是 0/1 而不是布尔值，所以不直接反序列化成结构体
struct Envelope115 {
    state: bool,
    message: String,
    data: Value,
}

fn get_115(http: &reqwest::Client, url: String) -> reqwest::RequestBuilder {
    http.get(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, "https://115.com/")
}

/// 读取 115 的响应。不是 JSON 时（被风控拦截返回了 HTML 等）报出 HTTP 状态，并把开头一段打到终端方便排查
async fn read_115(response: reqwest::Response, step: &str) -> Result<Envelope115> {
    let status = response.status();
    let body = response.text().await?;
    let value: Value = serde_json::from_str(body.trim()).map_err(|_| {
        let head: String = body.chars().take(200).collect();
        eprintln!("[allpan] 115 {step}返回的不是 JSON（HTTP {}）：{head}", status.as_u16());
        AppError::Api(format!("115 {step}返回了无法识别的内容（HTTP {}）", status.as_u16()))
    })?;
    let message = ["message", "error", "msg"]
        .iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .to_owned();
    Ok(Envelope115 {
        state: truthy(value.get("state")),
        message,
        data: value.get("data").cloned().unwrap_or(Value::Null),
    })
}

/// 兼容 true/false、1/0、"1"/"0" 三种写法
fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !matches!(s.trim(), "" | "0" | "false"),
        _ => false,
    }
}

/// 数字或数字字符串
fn as_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn as_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

async fn start_115(http: &reqwest::Client) -> Result<Session> {
    let response = get_115(http, format!("{QR_115}/api/1.0/web/1.0/token/")).send().await?;
    let envelope = read_115(response, "二维码接口").await?;
    let data = &envelope.data;
    let uid = as_text(data.get("uid"));
    if !envelope.state || uid.is_empty() {
        let reason = if envelope.message.is_empty() { String::new() } else { format!("：{}", envelope.message) };
        return Err(AppError::Api(format!("没有拿到 115 的二维码凭据{reason}")));
    }
    let time = as_int(data.get("time")).unwrap_or_default();
    let sign = as_text(data.get("sign"));
    let image = image_115(&as_text(data.get("qrcode")), &uid)?;
    Ok(Session {
        image,
        state: json!({ "provider": "pan115", "uid": uid, "time": time, "sign": sign }),
    })
}

async fn poll_115(http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let uid = state.get("uid").and_then(Value::as_str).unwrap_or_default();
    let time = state.get("time").and_then(Value::as_i64).unwrap_or_default();
    let sign = state.get("sign").and_then(Value::as_str).unwrap_or_default();
    let url = format!("{QR_115}/get/status/?uid={uid}&time={time}&sign={sign}&_={}", now_millis());
    // 这是长轮询，没人扫码时服务器会挂住一段时间；超时就当作还在等待，前端会接着轮询
    let response = match get_115(http, url).send().await {
        Ok(response) => response,
        Err(e) if e.is_timeout() => return Ok(Outcome::Waiting),
        Err(e) => return Err(e.into()),
    };
    let envelope = match read_115(response, "扫码状态接口").await {
        Ok(envelope) => envelope,
        Err(AppError::Network(e)) if e.is_timeout() => return Ok(Outcome::Waiting),
        Err(e) => return Err(e),
    };
    if !envelope.state {
        // 二维码过期后 state 也会变成 0
        if envelope.message.contains("过期") || envelope.message.contains("失效") {
            return Ok(Outcome::Expired);
        }
        let reason = if envelope.message.is_empty() { String::new() } else { format!("：{}", envelope.message) };
        return Err(AppError::Api(format!("115 的扫码状态查询失败{reason}")));
    }
    // 长轮询超时的响应可能没有 status 字段，按等待处理
    let status = as_int(envelope.data.get("status")).unwrap_or(0);
    match status {
        -1 => Ok(Outcome::Expired),
        -2 => Ok(Outcome::Canceled),
        1 => Ok(Outcome::Scanned),
        2 => {
            let form = [("account", uid), ("app", APP_115)];
            let response = http
                .post(format!("{PASSPORT_115}/app/1.0/{APP_115}/1.0/login/qrcode/"))
                .header(reqwest::header::USER_AGENT, UA)
                .header(reqwest::header::REFERER, "https://115.com/")
                .form(&form)
                .send()
                .await?;
            let result = read_115(response, "登录接口").await?;
            if !result.state {
                let reason = if result.message.is_empty() { String::new() } else { format!("：{}", result.message) };
                return Err(AppError::Api(format!("115 扫码确认后换取登录凭据失败{reason}")));
            }
            let cookie = result.data.get("cookie").cloned().unwrap_or(Value::Null);
            let mut pairs = Vec::new();
            for key in ["UID", "CID", "SEID", "KID"] {
                let value = cookie.get(key).and_then(Value::as_str).unwrap_or_default();
                if value.is_empty() && key != "KID" {
                    return Err(AppError::Api(format!("扫码成功但没有拿到 {key}")));
                }
                if !value.is_empty() {
                    pairs.push((key.to_owned(), value.to_owned()));
                }
            }
            Ok(Outcome::Confirmed(json!({ "cookie": cookie_line(&pairs) })))
        }
        _ => Ok(Outcome::Waiting),
    }
}

// ---------- 百度 ----------

/// getqrcode 的响应可能被 JSONP 回调包裹，截取花括号里的 JSON 再解析
async fn start_baidu(http: &reqwest::Client) -> Result<Session> {
    #[derive(Deserialize)]
    struct QrData {
        #[serde(default)]
        errno: i64,
        #[serde(default)]
        sign: String,
        #[serde(default)]
        imgurl: String,
    }
    let gid = random_hex_upper(32);
    let ts = now_millis();
    let text = get(
        http,
        format!("{PASSPORT_BAIDU}/v2/api/getqrcode?lp=pc&qrloginfrom=pc&gid={gid}&callback=&apiver=v3&tt={ts}&tpl=netdisk&_={ts}"),
    )
    .send()
    .await?
    .text()
    .await?;
    let begin = text.find('{').ok_or_else(|| AppError::Api("百度二维码接口无响应".into()))?;
    let end = text.rfind('}').map(|i| i + 1).unwrap_or(text.len());
    let data: QrData = serde_json::from_str(&text[begin..end])?;
    if data.errno != 0 || data.sign.is_empty() || data.imgurl.is_empty() {
        return Err(AppError::Api("百度二维码获取失败".into()));
    }
    // imgurl 不带协议头（passport.baidu.com/v2/api/qrcode?...），官方 PNG 原样转给前端
    let img = if data.imgurl.starts_with("http") {
        data.imgurl
    } else {
        format!("https://{}", data.imgurl.trim_start_matches("//"))
    };
    let png = get(http, img).send().await?.error_for_status()?.bytes().await?;
    Ok(Session {
        image: format!("data:image/png;base64,{}", STANDARD.encode(&png)),
        state: json!({ "provider": "baidu", "sign": data.sign, "gid": gid }),
    })
}

async fn poll_baidu(http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let sign = state.get("sign").and_then(Value::as_str).unwrap_or_default();
    let gid = state.get("gid").and_then(Value::as_str).unwrap_or_default();
    let ts = now_millis();
    // 长轮询：手机端扫码/确认/取消都会立刻返回，超时约 40 秒
    let text = match tokio::time::timeout(
        std::time::Duration::from_secs(45),
        get(
            http,
            format!("{PASSPORT_BAIDU}/channel/unicast?channel_id={sign}&tpl=netdisk&gid={gid}&callback=&apiver=v3&tt={ts}&_={ts}"),
        )
        .send(),
    )
    .await
    {
        Ok(resp) => resp?.text().await?,
        Err(_) => return Ok(Outcome::Waiting),
    };
    let begin = match text.find('{') {
        Some(i) => i,
        None => return Ok(Outcome::Waiting),
    };
    let end = text.rfind('}').map(|i| i + 1).unwrap_or(text.len());
    let Ok(value) = serde_json::from_str::<Value>(&text[begin..end]) else {
        return Ok(Outcome::Waiting);
    };
    // channel_v 是 JSON 字符串：status 0 且有 v 才是已确认；其余状态视为已扫码待确认
    let Some(channel) = value.get("channel_v").and_then(Value::as_str) else {
        return Ok(Outcome::Waiting);
    };
    let Ok(channel) = serde_json::from_str::<Value>(channel) else {
        return Ok(Outcome::Scanned);
    };
    let v = channel.get("v").and_then(Value::as_str).unwrap_or_default();
    if channel.get("status").and_then(Value::as_i64) != Some(0) || v.is_empty() {
        return Ok(Outcome::Scanned);
    }
    // 用 v 换 BDUSS/STOKEN Cookie
    let secs = chrono::Utc::now().timestamp();
    let response = get(
        http,
        format!(
            "{PASSPORT_BAIDU}/v3/login/main/qrbdusslogin?v={v}&bduss={v}&loginVersion=v4&qrcode=1&tpl=netdisk\
             &apiver=v3&tt={ts}&traceid=&time={secs}&alg=v3&callback="
        ),
    )
    .send()
    .await?;
    let cookies = collect_cookies(&response);
    let mut bduss = None;
    let mut stoken = None;
    for (name, value) in cookies {
        match name.as_str() {
            "BDUSS" if !value.is_empty() => bduss = Some(value),
            "STOKEN" if !value.is_empty() => stoken = Some(value),
            _ => {}
        }
    }
    let Some(bduss) = bduss else {
        return Err(AppError::Api("百度扫码已确认，但没有换到 BDUSS，请重试".into()));
    };
    let mut pairs = vec![("BDUSS".to_owned(), bduss)];
    if let Some(stoken) = stoken {
        pairs.push(("STOKEN".to_owned(), stoken));
    }
    Ok(Outcome::Confirmed(json!({ "cookie": cookie_line(&pairs) })))
}

// ---------- 夸克 ----------

async fn start_quark(http: &reqwest::Client) -> Result<Session> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let response = http
        .post(format!(
            "{UOP_QUARK}/cas/ajax/getTokenForQrcodeLogin?client_id={QUARK_CLIENT_ID}&v=1.2&request_id={request_id}"
        ))
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, PAN_QUARK)
        .send()
        .await?;
    let value: Value = response.json().await?;
    let token = value
        .pointer("/data/members/token")
        .or_else(|| value.get("data").and_then(|d| d.get("token")))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AppError::Api("夸克的二维码接口没有返回令牌".into()))?;
    let qr = format!(
        "https://su.quark.cn/4_eMHBJ?token={token}&client_id={QUARK_CLIENT_ID}&ssb=weblogin\
         &uc_param_str=&uc_biz_str={QUARK_BIZ}"
    );
    Ok(Session {
        image: svg_of(&qr)?,
        state: json!({ "provider": "quark", "token": token, "requestId": request_id }),
    })
}

async fn poll_quark(http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let token = state.get("token").and_then(Value::as_str).unwrap_or_default();
    let request_id = state.get("requestId").and_then(Value::as_str).unwrap_or_default();
    let response = get(
        http,
        format!(
            "{UOP_QUARK}/cas/ajax/getServiceTicketByQrcodeToken?client_id={QUARK_CLIENT_ID}&v=1.2\
             &token={token}&request_id={request_id}"
        ),
    )
    .send()
    .await?;
    let value: Value = response.json().await?;
    let text = value.to_string();
    // 未扫码时上游就回 50004002「Token Not Found」，按等待处理而不是过期
    let status = value.get("status").and_then(Value::as_i64).unwrap_or_default();
    if let Some(ticket) = value.pointer("/data/members/service_ticket").and_then(Value::as_str) {
        let cookie = exchange_quark_cookie(http, ticket).await?;
        return Ok(Outcome::Confirmed(json!({ "cookie": cookie })));
    }
    if status == 50004002 && !text.contains("Token Not Found") {
        return Ok(Outcome::Expired);
    }
    if matches!(status, 20000 | 50000 | 50004003) {
        return Ok(Outcome::Scanned);
    }
    Ok(Outcome::Waiting)
}

/// 用 service_ticket 换夸克 Cookie：先 account/info 发 ticket，再访问首页合并会话 Cookie
async fn exchange_quark_cookie(http: &reqwest::Client, ticket: &str) -> Result<String> {
    let mut jar: Vec<(String, String)> = Vec::new();
    let merge = |jar: &mut Vec<(String, String)>, pairs: Vec<(String, String)>| {
        for (name, value) in pairs {
            if let Some(slot) = jar.iter_mut().find(|(n, _)| *n == name) {
                slot.1 = value;
            } else {
                jar.push((name, value));
            }
        }
    };
    let first = http
        .get(format!("{PAN_QUARK}/account/info?st={ticket}"))
        .header(reqwest::header::USER_AGENT, UA)
        .send()
        .await?;
    merge(&mut jar, collect_cookies(&first));
    let cookie = cookie_line(&jar);
    let home = http
        .get(PAN_QUARK)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await?;
    merge(&mut jar, collect_cookies(&home));
    let cookie = cookie_line(&jar);
    if !cookie.contains("__puus=") && !cookie.contains("__pus=") {
        return Err(AppError::Api("已扫码确认，但没有换到有效的夸克 Cookie，请重试一次".into()));
    }
    // drive-pc config 复核 Cookie 有效性
    let config = http
        .get("https://drive-pc.quark.cn/1/clouddrive/config")
        .query(&[("pr", "ucpro"), ("fr", "pc")])
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, PAN_QUARK)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await?;
    let ok = config
        .json::<Value>()
        .await
        .ok()
        .and_then(|v| v.get("status").and_then(Value::as_i64))
        == Some(200);
    if !ok {
        return Err(AppError::Api("夸克 Cookie 验证未通过，请重试一次".into()));
    }
    Ok(cookie)
}

// ---------- UC 网盘 ----------

/// UC 的 CAS 和夸克同族（uop），只是域名和 client id 不同
const OPEN_UC: &str = "https://api.open.uc.cn";
const UC_CLIENT_ID: &str = "381";
const PAN_UC: &str = "https://drive.uc.cn";
/// 扫码确认页深链：手机 UC 浏览器 App 扫码后唤起
const UC_CONFIRM_PAGE: &str =
    "https://su.uc.cn/1_n0ZCv?uc_param_str=dsdnfrpfbivesscpgimibtbmnijblauputogpintnwktprchmt";
const UC_BIZ_STR: &str = "S%3Acustom%7CC%3Atitlebar_fix";

async fn start_uc(http: &reqwest::Client) -> Result<Session> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let response = http
        .post(format!(
            "{OPEN_UC}/cas/ajax/getTokenForQrcodeLogin?client_id={UC_CLIENT_ID}&v=1.2&request_id={request_id}"
        ))
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, PAN_UC)
        .send()
        .await?;
    let value: Value = response.json().await?;
    let token = value
        .pointer("/data/members/token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AppError::Api("UC 网盘的二维码接口没有返回令牌".into()))?;
    // 官方扫码组件的二维码内容：确认页深链 + token + client_id + 业务串
    let qr = format!("{UC_CONFIRM_PAGE}&token={token}&client_id={UC_CLIENT_ID}&uc_biz_str={UC_BIZ_STR}");
    Ok(Session { image: svg_of(&qr)?, state: json!({ "provider": "uc", "token": token, "requestId": request_id }) })
}

async fn poll_uc(http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let token = state.get("token").and_then(Value::as_str).unwrap_or_default();
    let request_id = state.get("requestId").and_then(Value::as_str).unwrap_or_default();
    // 不走夸克的 get() 助手：Referer 要带 UC 自己的域
    let response = http
        .get(format!(
            "{OPEN_UC}/cas/ajax/getServiceTicketByQrcodeToken?client_id={UC_CLIENT_ID}&v=1.2\
             &token={token}&request_id={request_id}"
        ))
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, PAN_UC)
        .send()
        .await?;
    let value: Value = response.json().await?;
    if let Some(ticket) = value.pointer("/data/members/service_ticket").and_then(Value::as_str) {
        let cookie = exchange_uc_cookie(http, ticket).await?;
        return Ok(Outcome::Confirmed(json!({ "cookie": cookie })));
    }
    let status = value.get("status").and_then(Value::as_i64).unwrap_or_default();
    match status {
        // 实测：新令牌未扫码返回 50004001 "Query result is empty"（官方组件的继续轮询态）
        50004001 => Ok(Outcome::Waiting),
        // 与夸克同族：50004002 Token Not Found = 令牌已失效（真实令牌过期后才出现）
        50004002 => Ok(Outcome::Expired),
        _ => Ok(Outcome::Expired),
    }
}

/// 用 service_ticket 换 UC Cookie：account/info 发 ticket，再访问首页合并会话
/// Cookie（与夸克同构，域换成 drive.uc.cn / pc-api.uc.cn）
async fn exchange_uc_cookie(http: &reqwest::Client, ticket: &str) -> Result<String> {
    let mut jar: Vec<(String, String)> = Vec::new();
    let merge = |jar: &mut Vec<(String, String)>, pairs: Vec<(String, String)>| {
        for (name, value) in pairs {
            if let Some(slot) = jar.iter_mut().find(|(n, _)| *n == name) {
                slot.1 = value;
            } else {
                jar.push((name, value));
            }
        }
    };
    let first = http
        .get(format!("{PAN_UC}/account/info?st={ticket}"))
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, PAN_UC)
        .send()
        .await?;
    merge(&mut jar, collect_cookies(&first));
    let cookie = cookie_line(&jar);
    let home = http
        .get(PAN_UC)
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await?;
    merge(&mut jar, collect_cookies(&home));
    let cookie = cookie_line(&jar);
    if !cookie.contains("__puus=") && !cookie.contains("__pus=") {
        return Err(AppError::Api("已扫码确认，但没有换到有效的 UC Cookie，请重试一次".into()));
    }
    // pc-api config 复核 Cookie 有效性
    let config = http
        .get("https://pc-api.uc.cn/1/clouddrive/config")
        .query(&[("pr", "UCBrowser"), ("fr", "pc")])
        .header(reqwest::header::USER_AGENT, UA)
        .header(reqwest::header::REFERER, PAN_UC)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await?;
    let ok = config
        .json::<Value>()
        .await
        .ok()
        .and_then(|v| v.get("status").and_then(Value::as_i64))
        == Some(200);
    if !ok {
        return Err(AppError::Api("UC Cookie 验证未通过，请重试一次".into()));
    }
    Ok(cookie)
}

// ---------- 123 云盘 ----------

const LOGIN_123: &str = "https://user.123pan.cn/api/user";
/// 123 扫码轮询的 loginStatus（官方登录页枚举：0 未扫 / 1 已扫 / 4 过期）
const QR_123_WAITING: i64 = 0;
const QR_123_SCANNED: i64 = 1;
const QR_123_EXPIRED: i64 = 4;

fn login_123_get(http: &reqwest::Client, url: String) -> reqwest::RequestBuilder {
    http.get(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header("platform", "web")
        .header("app-version", "132")
        .header("loginuuid", uuid::Uuid::new_v4().to_string())
}

/// 123 登录域的 JSON POST（微信票据换 token 用）
async fn login_123_post(http: &reqwest::Client, url: String, body: Value) -> Result<Value> {
    let response = http
        .post(url)
        .header(reqwest::header::USER_AGENT, UA)
        .header("platform", "web")
        .header("app-version", "132")
        .header("loginuuid", uuid::Uuid::new_v4().to_string())
        .json(&body)
        .send()
        .await?;
    response
        .json()
        .await
        .map_err(|_| AppError::Api("123 云盘登录域没有返回有效数据".into()))
}

async fn start_pan123(http: &reqwest::Client) -> Result<Session> {
    let response = login_123_get(http, format!("{LOGIN_123}/qr-code/generate")).send().await?;
    let value: Value = response
        .json()
        .await
        .map_err(|_| AppError::Api("123 云盘扫码登录没有返回有效数据".into()))?;
    if as_int(value.get("code")) != Some(0) {
        let message = value.get("message").and_then(Value::as_str).unwrap_or("未知原因");
        return Err(AppError::Api(format!("123 云盘扫码登录初始化失败：{message}")));
    }
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    let uni_id = data.get("uniID").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("123 云盘扫码登录没有拿到会话标识".into()))?;
    let content = data.get("url").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("123 云盘扫码登录没有拿到二维码内容".into()))?;
    Ok(Session { image: svg_of(content)?, state: json!({ "provider": "pan123", "uniID": uni_id }) })
}

async fn poll_pan123(http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let uni_id = state.get("uniID").and_then(Value::as_str).unwrap_or_default();
    let response = login_123_get(http, format!("{LOGIN_123}/qr-code/result?uniID={uni_id}&remember=true"))
        .send()
        .await?;
    let value: Value = response
        .json()
        .await
        .map_err(|_| AppError::Api("123 云盘扫码状态没有返回有效数据".into()))?;
    match as_int(value.get("code")) {
        // 确认时接口返回 code 200：App 扫码直接带 token；微信扫码要先换 wxCode 再登录
        Some(200) => {
            if let Some(token) = value.pointer("/data/token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Ok(Outcome::Confirmed(json!({ "token": token })));
            }
            // 微信扫码：uniID 换 wxCode，再提交 sign_in 换登录 JWT
            let wx = login_123_post(http, format!("{LOGIN_123}/qr-code/wx_code"), json!({ "uniID": uni_id })).await?;
            if as_int(wx.get("code")) != Some(0) {
                let message = wx.get("message").and_then(Value::as_str).unwrap_or("未知原因");
                return Err(AppError::Api(format!("微信扫码登录失败：{message}")));
            }
            let wx_code = wx.pointer("/data/wxCode").and_then(Value::as_str).filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Api("微信扫码确认但没有拿到登录票据，请重新扫码".into()))?;
            let signed = login_123_post(
                http,
                format!("{LOGIN_123}/user/sign_in"),
                json!({ "from": "web", "wechat_code": wx_code, "type": 4, "remember": true }),
            )
            .await?;
            if as_int(signed.get("code")) != Some(200) {
                let message = signed.get("message").and_then(Value::as_str).unwrap_or("未知原因");
                return Err(AppError::Api(format!("微信扫码登录失败：{message}")));
            }
            let token = signed.pointer("/data/token").and_then(Value::as_str).filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Api("微信扫码登录成功但没有拿到有效的登录令牌".into()))?;
            Ok(Outcome::Confirmed(json!({ "token": token })))
        }
        Some(0) => {
            let status = as_int(value.pointer("/data/loginStatus")).unwrap_or(QR_123_WAITING);
            match status {
                QR_123_SCANNED => Ok(Outcome::Scanned),
                QR_123_EXPIRED => Ok(Outcome::Expired),
                _ => Ok(Outcome::Waiting),
            }
        }
        // 长轮询期间偶发的其他业务码按等待处理
        _ => Ok(Outcome::Waiting),
    }
}

// ---------- 天翼云盘 ----------

const QR_TIANYI: &str = "https://open.e.189.cn/api/logbox";
/// 天翼扫码确认后的 loginStatus
const QR_TIANYI_CONFIRMED: i64 = 0;
const QR_TIANYI_EXPIRED: i64 = -11002;

/// 天翼扫码会话：登录链 Cookie + appConf 参数 + uuid/encryuuid
#[derive(Deserialize, Serialize)]
struct TianyiQrState {
    cookies: String,
    req_id: String,
    param_id: String,
    state: String,
    return_url: String,
    is_oauth2: bool,
    uuid: String,
    encry_uuid: String,
}

/// 天翼登录入口跳转链：拿 lt/reqId 和 open.e.189.cn 的 Cookie（与密码登录同一入口）
async fn tianyi_login_chain(http: &reqwest::Client) -> Result<(String, String, String)> {
    let mut hops = "https://cloud.189.cn/api/portal/loginUrl.action?redirectURL=https%3A%2F%2Fcloud.189.cn%2Fweb%2Fredirect.html"
        .to_owned();
    let mut pairs: Vec<(String, String)> = Vec::new();
    let cookie_line_of = |pairs: &[(String, String)]| {
        pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
    };
    let mut final_url = String::new();
    for _ in 0..8 {
        // 手动逐跳跟随：每一跳都带上前面积累的 Cookie（curl jar 的等价行为，
        // 自动跟随时 reqwest 不回传 Cookie，会话建立不起来，appConf 会报非正确来源）
        let mut request = http.get(&hops).header(reqwest::header::REFERER, "https://cloud.189.cn/");
        if !pairs.is_empty() {
            request = request.header(reqwest::header::COOKIE, cookie_line_of(&pairs));
        }
        let response = request
            .send()
            .await
            .map_err(|e| AppError::Api(format!("天翼登录页打不开（{e}）")))?;
        for value in response.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(line) = value.to_str()
                && let Some((name, val)) = line.split(';').next().and_then(|p| p.split_once('=')) {
                    if let Some(slot) = pairs.iter_mut().find(|(n, _)| n == name) {
                        slot.1 = val.trim().to_owned();
                    } else {
                        pairs.push((name.trim().to_owned(), val.trim().to_owned()));
                    }
                }
        }
        match response.headers().get(reqwest::header::LOCATION) {
            Some(next) => hops = resolve_qr_url(&hops, next.to_str().unwrap_or_default()),
            None => {
                final_url = hops;
                break;
            }
        }
    }
    if final_url.is_empty() {
        return Err(AppError::Api("天翼登录跳转链异常，请重试".into()));
    }
    let params = url_query_pairs(&final_url);
    let lt = params.get("lt").cloned().unwrap_or_default();
    let req_id = params.get("reqId").cloned().unwrap_or_default();
    let cookies = cookie_line_of(&pairs);
    Ok((cookies, lt, req_id))
}

/// 天翼扫码专用客户端：open.e.189.cn 的 POST 对 HTTP/2 有网关兼容问题，固定 HTTP/1.1；
/// 重定向不自动跟随——登录链的 Cookie 要逐跳积累（自动跟随时 reqwest 不回传 Cookie）
fn tianyi_client() -> Result<reqwest::Client> {
    // 扫码弹窗期间每 1-2s 轮询一次：每次重建客户端 = 每次重新 TCP+TLS 握手。
    // 客户端本身无会话状态（登录 Cookie 逐跳手动收集），缓存复用连接池
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::ClientBuilder::new()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Internal(format!("HTTP 客户端初始化失败（{e}）")))?;
    let _ = CLIENT.set(client.clone());
    Ok(client)
}

/// 解析天翼登录域的 JSON 响应；失败时打原文便于定位
async fn tianyi_json(response: reqwest::Response) -> Result<Value> {
    let body = response.text().await.unwrap_or_default();
    serde_json::from_str(&body).map_err(|e| {
        AppError::Api(format!(
            "天翼扫码响应无法识别（{}）：{}",
            body.chars().take(200).collect::<String>(),
            e
        ))
    })
}

async fn start_tianyi(_http: &reqwest::Client) -> Result<Session> {
    let http = tianyi_client()?;
    let (cookies, lt, req_id) = tianyi_login_chain(&http).await?;
    let referer = "https://open.e.189.cn/api/logbox/separate/web/index.html?appId=cloud";
    let form = |url: String, body: String| {
        http.post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(reqwest::header::REFERER, referer)
            .header("lt", &lt)
            .header("reqId", &req_id)
            .header(reqwest::header::COOKIE, &cookies)
            .body(body)
    };
    // appConf：官方 body 是 version=2.0&appKey=cloud（body 用错会 22001 非正确来源）
    let conf = tianyi_json(
        form(format!("{QR_TIANYI}/oauth2/appConf.do"), "version=2.0&appKey=cloud".to_owned())
            .send()
            .await?,
    )
    .await?;
    if as_int(conf.get("result")) != Some(0) {
        let message = conf.get("msg").and_then(Value::as_str).unwrap_or("未知原因");
        return Err(AppError::Api(format!("天翼扫码登录初始化失败：{message}")));
    }
    let conf_data = conf.get("data").cloned().unwrap_or(Value::Null);
    let app_key = conf_data.get("appKey").and_then(Value::as_str).unwrap_or("cloud").to_owned();
    let param_id = conf_data.get("paramId").and_then(Value::as_str).unwrap_or_default().to_owned();
    let state_value = conf_data.get("state").and_then(Value::as_str).unwrap_or_default().to_owned();
    let return_url = conf_data.get("returnUrl").and_then(Value::as_str).unwrap_or_default().to_owned();
    let is_oauth2 = conf_data.get("isOauth2").and_then(Value::as_bool).unwrap_or(true);

    // getUUID：uuid / encryuuid / encodeuuid 都在顶层；uuid 就是二维码要编码的完整确认 URL
    let uuid_response = tianyi_json(
        form(
            format!("{QR_TIANYI}/oauth2/getUUID.do"),
            format!("version=2.0&appKey={app_key}"),
        )
        .send()
        .await?,
    )
    .await?;
    let uuid = uuid_response.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("天翼扫码登录没有拿到二维码内容".into()))?
        .to_owned();
    let encry_uuid = uuid_response.get("encryuuid").and_then(Value::as_str).unwrap_or_default().to_owned();

    let qr_state = TianyiQrState {
        cookies,
        req_id,
        param_id,
        state: state_value,
        return_url,
        is_oauth2,
        uuid,
        encry_uuid,
    };
    let value = serde_json::to_value(&qr_state)?;
    Ok(Session { image: svg_of(&qr_state.uuid)?, state: json!({ "provider": "tianyi", "qr": value }) })
}

async fn poll_tianyi(_http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let http = tianyi_client()?;
    let qr: TianyiQrState = serde_json::from_value(state.get("qr").cloned().unwrap_or(Value::Null))
        .map_err(|_| AppError::Invalid("天翼扫码会话数据不完整，请重新扫码".into()))?;
    let referer = "https://open.e.189.cn/api/logbox/separate/web/index.html?appId=cloud";
    let now = chrono::Local::now();
    // date 的末位要追加一个 0-23 的随机数（官方登录页如此，服务端校验这个格式）
    let date = format!("{}{}", now.format("%Y-%m-%d%H:%M:%S"), (now.timestamp_subsec_nanos() % 24) as u8);
    let body = [
        ("appId", "cloud".to_owned()),
        ("encryuuid", qr.encry_uuid.clone()),
        ("date", date),
        ("uuid", qr.uuid.clone()),
        ("returnUrl", qr.return_url.clone()),
        ("clientType", "1".to_owned()),
        ("timeStamp", now.timestamp_millis().to_string()),
        ("cb_SaveName", "0".to_owned()),
        ("isOauth2", qr.is_oauth2.to_string()),
        ("state", qr.state.clone()),
        ("paramId", qr.param_id.clone()),
    ];
    let response = http
        .post(format!("{QR_TIANYI}/oauth2/qrcodeLoginState.do"))
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(reqwest::header::REFERER, referer)
        .header(reqwest::header::ORIGIN, "https://open.e.189.cn")
        .header("X-Requested-With", "XMLHttpRequest")
        .header("REQID", &qr.req_id)
        .header(reqwest::header::COOKIE, &qr.cookies)
        .form(&body)
        .send()
        .await?;
    let value = tianyi_json(response).await?;
    // 轮询状态在顶层 status：0 确认（redirectUrl 落地）、-11002 过期、-106 等待；
    // result/status 都是数字字符串，走宽松解析
    let status = as_int(value.get("status"));
    match status {
        Some(QR_TIANYI_CONFIRMED) => {
            let redirect = value.get("redirectUrl").and_then(Value::as_str).unwrap_or_default().to_owned();
            if redirect.is_empty() {
                return Err(AppError::Api("天翼扫码已确认但没有拿到会话地址，请重试".into()));
            }
            let mut hops = redirect;
            let mut pairs: Vec<(String, String)> = Vec::new();
            for _ in 0..8 {
                let response = http.get(&hops).send().await
                    .map_err(|e| AppError::Api(format!("天翼扫码回跳失败（{e}）")))?;
                for header in response.headers().get_all(reqwest::header::SET_COOKIE) {
                    if let Ok(line) = header.to_str()
                        && let Some((name, val)) = line.split(';').next().and_then(|p| p.split_once('=')) {
                            if let Some(slot) = pairs.iter_mut().find(|(n, _)| n == name) {
                                slot.1 = val.trim().to_owned();
                            } else {
                                pairs.push((name.trim().to_owned(), val.trim().to_owned()));
                            }
                        }
                }
                match response.headers().get(reqwest::header::LOCATION) {
                    Some(next) => hops = resolve_qr_url(&hops, next.to_str().unwrap_or_default()),
                    None => break,
                }
            }
            let cookie = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
            if !cookie.contains("COOKIE_LOGIN_USER") {
                return Err(AppError::Auth("天翼扫码登录成功但没有拿到会话 Cookie，请重试".into()));
            }
            Ok(Outcome::Confirmed(json!({ "cookie": cookie })))
        }
        Some(QR_TIANYI_EXPIRED) => Ok(Outcome::Expired),
        Some(-11001) | Some(-134) => Err(AppError::Api("天翼扫码登录被拒绝或需要改用密码登录，请重试".into())),
        // 其余状态（-106 等待、-20099 重启等）按官方页面的方式继续轮询
        _ => Ok(Outcome::Waiting),
    }
}

// ---------- 迅雷云盘（OAuth 设备码流） ----------

const XLUSER: &str = "https://xluser-ssl.xunlei.com";
/// pan.xunlei.com 网页通道的 client id（官方登录页 xluser SDK 的 module 32 同款）。
/// 设备码流签发的是网页通道令牌：刷新不需要 client_secret，和浏览器导入的令牌同一待遇
const QR_XUNLEI_CLIENT_ID: &str = "Xqp0kJBXWhwaTpB6";
/// 官方授权页的 scope；offline 保证返回 refresh_token
const QR_XUNLEI_SCOPE: &str = "profile offline pan sso user";
/// 设备码流的轮询状态码：4050 等待扫码、4051 已扫码待确认
const QR_XUNLEI_PENDING: i64 = 4050;
const QR_XUNLEI_SCANNED: i64 = 4051;

/// 迅雷登录域的 JSON 请求（官方 SDK 默认请求就是 application/json + pan origin）
async fn xunlei_post(http: &reqwest::Client, url: String, body: Value) -> Result<Value> {
    let response = http
        .post(url)
        .header(reqwest::header::ORIGIN, "https://pan.xunlei.com")
        .header(reqwest::header::REFERER, "https://pan.xunlei.com/")
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).to_string();
        eprintln!("[allpan] 迅雷扫码返回的不是 JSON（HTTP {}）：{head}", status.as_u16());
        AppError::Api(format!("迅雷扫码登录返回了无法识别的内容（HTTP {}）", status.as_u16()))
    })
}

async fn start_xunlei(http: &reqwest::Client) -> Result<Session> {
    let value = xunlei_post(
        http,
        format!("{XLUSER}/v1/auth/device/code"),
        json!({ "client_id": QR_XUNLEI_CLIENT_ID, "scope": QR_XUNLEI_SCOPE }),
    )
    .await?;
    let device_code = value.get("device_code").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("迅雷扫码登录没有拿到设备码".into()))?
        .to_owned();
    // 二维码用官方短链（App 扫码直接唤起确认页）；短链缺省退回完整验证地址
    let content = ["short_uri_complete", "verification_uri_complete"]
        .iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .ok_or_else(|| AppError::Api("迅雷扫码登录没有拿到二维码内容".into()))?
        .to_owned();
    Ok(Session { image: svg_of(&content)?, state: json!({ "provider": "xunlei", "deviceCode": device_code }) })
}

async fn poll_xunlei(http: &reqwest::Client, state: &Value) -> Result<Outcome> {
    let device_code = state.get("deviceCode").and_then(Value::as_str).unwrap_or_default();
    if device_code.is_empty() {
        return Err(AppError::Invalid("迅雷扫码会话数据不完整，请重新扫码".into()));
    }
    let value = xunlei_post(
        http,
        format!("{XLUSER}/v1/auth/token"),
        json!({
            "client_id": QR_XUNLEI_CLIENT_ID,
            "device_code": device_code,
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
        }),
    )
    .await?;
    // 等待中的响应带 error 字段（authorization_pending 等），确认成功时才是令牌本体
    let error = value.get("error").and_then(Value::as_str).unwrap_or_default();
    if !error.is_empty() {
        return match as_int(value.get("error_code")) {
            Some(QR_XUNLEI_PENDING) => Ok(Outcome::Waiting),
            Some(QR_XUNLEI_SCANNED) => Ok(Outcome::Scanned),
            // 4052 令牌过期；兜底看字符串（slow_down 只是限频，继续等）
            Some(4052) => Ok(Outcome::Expired),
            _ if error.contains("expired") => Ok(Outcome::Expired),
            _ if error == "slow_down" => Ok(Outcome::Waiting),
            _ => Err(AppError::Api(format!("迅雷扫码登录失败：{error}"))),
        };
    }
    let refresh = value.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("迅雷扫码已确认但没有拿到刷新令牌，请重试".into()))?
        .to_owned();
    let access = value.get("access_token").and_then(Value::as_str).unwrap_or_default().to_owned();
    // 设备指纹本地生成（迅雷的设备 id 就是客户端自造的 32 位十六进制），
    // 存进凭据后每次续期都用同一台“设备”，服务端看到的会话才稳定
    let expires_in = as_int(value.get("expires_in")).unwrap_or(7200).max(60);
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(expires_in - 60)).to_rfc3339();
    Ok(Outcome::Confirmed(json!({
        "refreshToken": refresh,
        "accessToken": access,
        "expiresAt": expires_at,
        "clientId": QR_XUNLEI_CLIENT_ID,
        "deviceId": random_hex(32),
        "peerId": random_hex(32),
        "userId": value.get("sub").and_then(Value::as_str).unwrap_or_default(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::DriveKind;

    /// 实测冒烟：ALLPAN_LIVE_TESTS=1 时才打真实接口（匿名 QR 创建 + 快速轮询），
    /// 日常 cargo test 不联网
    fn live_enabled() -> bool {
        std::env::var("ALLPAN_LIVE_TESTS").as_deref() == Ok("1")
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("test runtime")
    }

    #[test]
    fn live_qr_start_all_kinds() {
        if !live_enabled() {
            return;
        }
        let rt = runtime();
        let http = reqwest::Client::new();
        for kind in [
            super::super::DriveKind::Pan115,
            super::super::DriveKind::Baidu,
            super::super::DriveKind::Quark,
            super::super::DriveKind::Uc,
            super::super::DriveKind::Pan123,
            super::super::DriveKind::Tianyi,
            super::super::DriveKind::Xunlei,
        ] {
            let session = rt.block_on(start(&http, kind)).unwrap_or_else(|e| panic!("{kind:?} start 失败：{e}"));
            // 百度转发官方 PNG，其余自绘 SVG
            assert!(
                session.image.starts_with("data:image/svg+xml;base64,")
                    || session.image.starts_with("data:image/png;base64,"),
                "{kind:?} 二维码不是合法的 data URI"
            );
            assert_eq!(
                session.state.get("provider").and_then(Value::as_str),
                Some(kind.as_str()),
                "{kind:?} 会话 provider 不匹配"
            );
        }
    }

    #[test]
    fn live_poll_waiting_states() {
        if !live_enabled() {
            return;
        }
        let rt = runtime();
        let http = reqwest::Client::new();
        // 迅雷：设备码流未扫 → 4050 → Waiting
        let session = rt.block_on(start(&http, DriveKind::Xunlei)).unwrap();
        let outcome = rt.block_on(poll(&http, DriveKind::Xunlei, &session.state)).unwrap();
        assert!(matches!(outcome, Outcome::Waiting), "迅雷未扫应判 Waiting");
        // UC：未扫 → 50004002 Token Not Found → Waiting
        let session = rt.block_on(start(&http, DriveKind::Uc)).unwrap();
        let outcome = rt.block_on(poll(&http, DriveKind::Uc, &session.state)).unwrap();
        assert!(matches!(outcome, Outcome::Waiting), "UC 未扫（50004001）应判 Waiting");
        // 123：未扫 → loginStatus 0 → Waiting
        let session = rt.block_on(start(&http, DriveKind::Pan123)).unwrap();
        let outcome = rt.block_on(poll(&http, DriveKind::Pan123, &session.state)).unwrap();
        assert!(matches!(outcome, Outcome::Waiting), "123 未扫应判 Waiting");
    }
}
