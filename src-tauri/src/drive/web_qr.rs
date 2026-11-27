//! 115 / 百度网盘 / 夸克网盘的扫码登录。
//!
//! 三个网盘的流程都是「生成二维码 → 轮询状态 → 换凭据」：
//! - 115：qrcodeapi 拿 uid/time/sign → 长轮询 status → passportapi 用 uid 换 UID/CID/SEID/KID。
//!   app 固定 alipaymini（p115client 的默认推荐：web 类型会踢掉浏览器会话且易触发风控）。
//! - 百度：passport getqrcode 拿 sign 和二维码图片 → channel/unicast 长轮询拿到 v →
//!   qrbdusslogin 换 BDUSS/STOKEN Cookie（二维码是官方 PNG，原样转发给前端展示）。
//! - 夸克：uop CAS 拿 token（二维码是 su.quark.cn 深链）→ 轮询拿 service_ticket →
//!   依次访问 pan.quark.cn 换 Cookie（必须拿到 __puus/__pus 才算有效）。
//!
//! 凭据只在本模块组装成 cookie 字符串交给账号管理，不写日志。

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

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
    /// 凭据（cookie 字符串）
    Confirmed(String),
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

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub async fn start(http: &reqwest::Client, kind: super::DriveKind) -> Result<Session> {
    match kind {
        super::DriveKind::Pan115 => start_115(http).await,
        super::DriveKind::Baidu => start_baidu(http).await,
        super::DriveKind::Quark => start_quark(http).await,
        _ => Err(AppError::Unsupported("该网盘的扫码登录")),
    }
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
            Ok(Outcome::Confirmed(cookie_line(&pairs)))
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
    Ok(Outcome::Confirmed(cookie_line(&pairs)))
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
        return exchange_quark_cookie(http, ticket).await.map(Outcome::Confirmed);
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
