//! OneDrive / Google Drive / Dropbox 的 OAuth 登录。
//!
//! 官网登录是浏览器授权，桌面端用本地回环回调承接（rclone 同款流程）：
//! 启动 127.0.0.1:53682 的回调服务 → 打开系统浏览器访问授权页 →
//! 用户登录后浏览器跳回本机 → 用 code 换 refresh token 交给账号管理。
//!
//! client_id/secret 用开源客户端共用的公共应用凭据（rclone/AlistGo 的，
//! 属于公开发布的客户端凭据）；这些应用只对本地回环回调放行，端口固定不可改。
//! 注意 Dropbox 的注册回调域是 `http://localhost:53682/`（其余是 127.0.0.1），
//! 必须按各应用的注册原样回传。绑定失败多半是端口被占用（如 rclone 正在跑）。

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::drive::DriveKind;
use crate::secrets::Credentials;
use crate::error::{AppError, Result};

/// rclone 公共 OneDrive 应用（授权域不限租户，个人/企业/OneDrive 均可登录）
const ONEDRIVE_CLIENT_ID: &str = "b15665d9-eda6-4092-8539-0eec376afd59";
const ONEDRIVE_CLIENT_SECRET: &str = "qtyfaBBYA403=unZUP40~_#";
/// rclone 与 AlistGo 共用的公共 Google 应用
const GOOGLE_CLIENT_ID: &str = "202264815644.apps.googleusercontent.com";
const GOOGLE_CLIENT_SECRET: &str = "X4Z3ca8xfWDb1Voo-F9a7ZxJ";
/// rclone 公共 Dropbox 应用
const DROPBOX_CLIENT_ID: &str = "5jcck7diasz0rqy";
const DROPBOX_CLIENT_SECRET: &str = "1n9m04y2zx7bf26";
/// rclone 公共 Box 应用
const BOX_CLIENT_ID: &str = "d0374ba6pgmaguie02ge15sv1mllndho";
const BOX_CLIENT_SECRET: &str = "grWXGU7zW6034GI54GuswaDQdE30QOfn";
/// 回调端口是 OAuth 应用注册时写死的，换端口会被服务端拒绝
const REDIRECT_URI: &str = "http://127.0.0.1:53682/";
/// Dropbox 的注册回调域用的是 localhost 字面量（其余应用用 127.0.0.1）
const REDIRECT_URI_LOCALHOST: &str = "http://localhost:53682/";
/// 授权链接里要百分号编码后的写法
const REDIRECT_URI_ENCODED: &str = "http%3A%2F%2F127.0.0.1%3A53682%2F";
const REDIRECT_URI_LOCALHOST_ENCODED: &str = "http%3A%2F%2Flocalhost%3A53682%2F";
const CALLBACK_PORT: u16 = 53682;
/// 等用户在浏览器完成登录的时限；授权页里输密码慢是常态，给足 5 分钟
const WAIT_TIMEOUT: Duration = Duration::from_secs(300);

const ONEDRIVE_AUTHORIZE: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const ONEDRIVE_TOKEN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const GOOGLE_AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN: &str = "https://oauth2.googleapis.com/token";
const DROPBOX_AUTHORIZE: &str = "https://www.dropbox.com/oauth2/authorize";
const DROPBOX_TOKEN: &str = "https://api.dropboxapi.com/oauth2/token";
const BOX_AUTHORIZE: &str = "https://account.box.com/api/oauth2/authorize";
const BOX_TOKEN: &str = "https://api.box.com/oauth2/token";
/// Files.ReadWrite 覆盖读写；offline_access 才会返回 refresh token
const ONEDRIVE_SCOPE: &str = "offline_access Files.Read Files.ReadWrite Files.Read.All Files.ReadWrite.All Sites.Read.All";
const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/drive";
/// token_access_type=offline 才会返回 refresh token
const DROPBOX_EXTRA: &str = "&token_access_type=offline";
/// 百度网盘开放平台（用户自有应用；回调域注册为 http://localhost:53682/）
const BAIDU_AUTHORIZE: &str = "https://openapi.baidu.com/oauth/2.0/authorize";
const BAIDU_TOKEN: &str = "https://openapi.baidu.com/oauth/2.0/token";

/// 一次 OAuth 会话的结果；start 时置 None，回调完成后写入（凭据键值表的 JSON）
type SessionResult = std::result::Result<Value, String>;

/// 发起授权时随 extra 传入的应用凭据（BaiduOpen 需要用户自有 app_key/secret），
/// 交换令牌时取回使用；其余 kind 为空表
static PENDING_EXTRA: Mutex<BTreeMap<String, Credentials>> = Mutex::new(BTreeMap::new());

/// kind → (代数, 结果)。重新发起登录时代数 +1，
/// 旧回调回来时对不上代数就丢弃，避免覆盖新一轮会话
static SESSIONS: Mutex<BTreeMap<&'static str, (u64, Option<SessionResult>)>> = Mutex::new(BTreeMap::new());

fn provider(kind: DriveKind) -> Result<(&'static str, &'static str)> {
    match kind {
        DriveKind::Onedrive
        | DriveKind::Gdrive
        | DriveKind::Dropbox
        | DriveKind::Box
        | DriveKind::BaiduOpen => Ok(match kind {
            DriveKind::Onedrive => ("onedrive", "Microsoft 账号"),
            DriveKind::Gdrive => ("gdrive", "Google 账号"),
            DriveKind::Dropbox => ("dropbox", "Dropbox 账号"),
            DriveKind::Box => ("box", "Box 账号"),
            // 百度开放平台用用户自己在 pan.baidu.com/union 注册的应用凭据
            _ => ("baiduopen", "百度网盘（开放平台）"),
        }),
        _ => Err(AppError::Unsupported("该网盘的 OAuth 登录")),
    }
}

/// BaiduOpen 的 client 凭据来自用户注册的应用（开始授权时随 extra 传入），
/// 不走内置公共凭据；其余 kind 照旧用内置的
fn client_with(kind: DriveKind, extra: Option<&Credentials>) -> (String, String) {
    let (default_id, default_secret) = client(kind);
    if kind != DriveKind::BaiduOpen {
        return (default_id.to_owned(), default_secret.to_owned());
    }
    let Some(extra) = extra else {
        return (default_id.to_owned(), default_secret.to_owned());
    };
    let id = extra.get("appKey").map(|s| s.trim()).filter(|s| !s.is_empty());
    let secret = extra.get("appSecret").map(|s| s.trim()).filter(|s| !s.is_empty());
    (
        id.unwrap_or(default_id).to_owned(),
        secret.unwrap_or(default_secret).to_owned(),
    )
}

fn client(kind: DriveKind) -> (&'static str, &'static str) {
    match kind {
        DriveKind::Gdrive => (GOOGLE_CLIENT_ID, GOOGLE_CLIENT_SECRET),
        DriveKind::Dropbox => (DROPBOX_CLIENT_ID, DROPBOX_CLIENT_SECRET),
        DriveKind::Box => (BOX_CLIENT_ID, BOX_CLIENT_SECRET),
        _ => (ONEDRIVE_CLIENT_ID, ONEDRIVE_CLIENT_SECRET),
    }
}

fn token_url(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Gdrive => GOOGLE_TOKEN,
        DriveKind::Dropbox => DROPBOX_TOKEN,
        DriveKind::Box => BOX_TOKEN,
        DriveKind::BaiduOpen => BAIDU_TOKEN,
        _ => ONEDRIVE_TOKEN,
    }
}

/// 各应用注册的回调原样串：Dropbox 用 localhost 字面量，其余用 127.0.0.1
fn redirect_uri(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Dropbox => REDIRECT_URI_LOCALHOST,
        _ => REDIRECT_URI,
    }
}

/// 授权页地址；state 用于回调时校验是不是我们发起的授权
fn authorize_url(kind: DriveKind, state: &str, extra: Option<&Credentials>) -> String {
    let (client_id, _) = client_with(kind, extra);
    match kind {
        DriveKind::Gdrive => format!(
            "{GOOGLE_AUTHORIZE}?client_id={client_id}&redirect_uri={REDIRECT_URI_ENCODED}&response_type=code\
             &scope={GOOGLE_SCOPE}&access_type=offline&prompt=consent&state={state}"
        ),
        DriveKind::Dropbox => format!(
            "{DROPBOX_AUTHORIZE}?client_id={client_id}&redirect_uri={REDIRECT_URI_LOCALHOST_ENCODED}&response_type=code\
             {DROPBOX_EXTRA}&state={state}"
        ),
        DriveKind::Box => format!(
            "{BOX_AUTHORIZE}?client_id={client_id}&redirect_uri={REDIRECT_URI_ENCODED}&response_type=code&state={state}"
        ),
        DriveKind::BaiduOpen => format!(
            "{BAIDU_AUTHORIZE}?client_id={client_id}&redirect_uri={REDIRECT_URI_ENCODED}&response_type=code             &scope=basic,netdisk&display=page&state={state}"
        ),
        _ => format!(
            "{ONEDRIVE_AUTHORIZE}?client_id={client_id}&redirect_uri={REDIRECT_URI_ENCODED}&response_type=code\
             &scope={ONEDRIVE_SCOPE}&state={state}"
        ),
    }
}

fn random_nonce() -> String {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).expect("系统随机源不可用");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// 发起 OAuth 登录：启动回环回调服务并打开系统浏览器。
/// 前端随后轮询 poll 直到拿到凭据或超时。
pub async fn start(kind: DriveKind, extra: Option<&Credentials>) -> Result<Value> {
    provider(kind)?;
    let (_, name) = provider(kind)?;
    // 端口是 OAuth 应用注册死的；被占用说明另一个登录正在进行或端口被别的程序占了
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", CALLBACK_PORT))
        .await
        .map_err(|e| {
            AppError::Api(format!(
                "OAuth 回调端口 {CALLBACK_PORT} 被占用（{e}），可能已有一个登录在进行，或 rclone 等工具正在使用该端口"
            ))
        })?;

    let state = random_nonce();
    let url = authorize_url(kind, &state, extra);
    // BaiduOpen 的应用凭据要随 extra 一路带到令牌交换
    PENDING_EXTRA.lock().expect("pending extra lock").insert(
        provider(kind)?.0.to_owned(),
        extra.cloned().unwrap_or_default(),
    );
    // 代数推进：旧回调的结果作废
    let generation = {
        let mut sessions = SESSIONS.lock().expect("oauth sessions lock");
        let entry = sessions.entry(provider(kind)?.0).or_insert((0, None));
        entry.0 += 1;
        entry.1 = None;
        entry.0
    };

    // 打开系统浏览器；失败不阻塞登录——授权链接会在错误信息里给出去不现实，
    // 这里直接报错让用户重试
    tauri_plugin_opener::open_url(&url, None::<&str>)
        .map_err(|e| AppError::Api(format!("无法打开浏览器完成授权（{e}）")))?;

    let task_extra = PENDING_EXTRA
        .lock()
        .expect("pending extra lock")
        .get(provider(kind)?.0)
        .cloned();
    let task_kind = kind;
    tauri::async_runtime::spawn(wait_callback(task_kind, generation, task_extra, listener, state));
    Ok(json!({ "provider": provider(kind)?.0, "name": name }))
}

/// 轮询 OAuth 登录结果
pub fn poll(kind: DriveKind) -> Result<Outcome> {
    provider(kind)?;
    let key = provider(kind)?.0;
    let mut sessions = SESSIONS.lock().expect("oauth sessions lock");
    let Some((_, slot)) = sessions.get_mut(key) else {
        return Err(AppError::Invalid("还没有发起 OAuth 登录，请先点击登录按钮".into()));
    };
    match slot.take() {
        None => Ok(Outcome::Waiting),
        Some(Ok(tokens)) => {
            sessions.remove(key);
            Ok(Outcome::Confirmed(tokens))
        }
        Some(Err(message)) => {
            sessions.remove(key);
            Err(AppError::Api(message))
        }
    }
}

pub enum Outcome {
    Waiting,
    /// 凭据键值表（refreshToken 等，交给账号管理）
    Confirmed(Value),
}

/// 回调服务主体：等浏览器跳回 → 解析 code → 换令牌 → 写回会话
async fn wait_callback(
    kind: DriveKind,
    generation: u64,
    extra: Option<Credentials>,
    listener: tokio::net::TcpListener,
    state: String,
) {
    let result = match tokio::time::timeout(WAIT_TIMEOUT, accept_callback(kind, listener, &state, extra.as_ref())).await {
        Ok(inner) => inner,
        Err(_) => Err("授权超时：请在 5 分钟内完成浏览器登录，或重新发起登录".to_owned()),
    };
    // 发出的凭据键与驱动 login() 的续期路径对齐；client 凭据一并带回，
    // 用户手动粘贴 refresh token 时驱动会退回内置默认值
    let tokens = result.map(|set| {
        let (client_id, client_secret) = client(kind);
        let mut credentials = json!({
            "refreshToken": set.refresh_token,
            "clientId": client_id,
            "clientSecret": client_secret,
        });
        if let Some(access) = set.access_token {
            credentials["accessToken"] = json!(access);
        }
        credentials
    });
    let key = provider(kind).map(|(k, _)| k).unwrap_or_default();
    let mut sessions = match SESSIONS.lock() {
        Ok(sessions) => sessions,
        Err(_) => return,
    };
    // 代数对不上说明用户又发起了新一轮登录，旧结果作废
    if let Some((_, slot)) = sessions.get_mut(key).filter(|(entry_generation, _)| *entry_generation == generation) {
        *slot = Some(tokens);
    }
}

struct TokenSet {
    access_token: Option<String>,
    refresh_token: String,
}

/// 接一次回调连接：读请求行拿 code，回一段提示页
async fn accept_callback(
    kind: DriveKind,
    listener: tokio::net::TcpListener,
    state: &str,
    extra: Option<&Credentials>,
) -> std::result::Result<TokenSet, String> {
    let (mut stream, _) = listener.accept().await.map_err(|e| format!("回调服务接收连接失败（{e}）"))?;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buffer = Vec::new();
    // 请求头一般几百字节，读到头结束就够；限 8KB 防异常客户端
    let mut chunk = [0u8; 2048];
    loop {
        let n = stream.read(&mut chunk).await.map_err(|e| format!("读取回调请求失败（{e}）"))?;
        if n == 0 || buffer.len() > 8192 {
            break;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let request = String::from_utf8_lossy(&buffer);
    // GET /?code=...&state=... HTTP/1.1
    let target = request.split_whitespace().nth(1).unwrap_or_default();
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or_default();
    let mut code = String::new();
    let mut returned_state = String::new();
    let mut error = String::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "code" => code = v.to_owned(),
            "state" => returned_state = v.to_owned(),
            "error" | "error_description" if error.is_empty() => error = v.to_owned(),
            _ => {}
        }
    }
    let (page_status, page_text) = if code.is_empty() {
        ("登录未完成", "浏览器返回了失败状态，请重新发起登录")
    } else {
        ("登录成功", "已获取授权，可以关闭这个页面回到 AllPan")
    };
    let page = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{page_status}</title>\
         <style>body{{font-family:system-ui;display:grid;place-items:center;min-height:90vh;margin:0}}\
         h1{{font-size:22px}}</style></head><body><h1>{page_status}</h1><p>{page_text}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;

    if !error.is_empty() {
        return Err(format!("浏览器授权被取消或失败：{error}"));
    }
    if code.is_empty() {
        return Err("回调里没有授权码，请重新发起登录".to_owned());
    }
    if returned_state != state {
        return Err("回调状态校验失败（state 不匹配），请重新发起登录".to_owned());
    }
    exchange_code(kind, &code, extra).await
}

/// code 换令牌；两家都是标准 form 表单 + JSON 响应
async fn exchange_code(
    kind: DriveKind,
    code: &str,
    extra: Option<&Credentials>,
) -> std::result::Result<TokenSet, String> {
    let (client_id, client_secret) = client_with(kind, extra);
    // 切换客户端：每次换令牌实时探测代理状态（开关即改即生效）
    let switch = crate::net_proxy::SwitchingClient::new()
        .map_err(|e| format!("HTTP 客户端构建失败：{e}"))?;
    let http = switch.client();
    let response = http
        .post(token_url(kind))
        .form(&[
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri(kind)),
        ])
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| {
            // 打全错误源链：连接被拒/代理失败/超时的区分全在最底层 cause 里
            crate::net_proxy::hint_when_missing();
            let mut cause = std::error::Error::source(&e);
            while let Some(link) = cause {
                eprintln!("[allpan]   ↳ caused by: {link}");
                cause = link.source();
            }
            // UI 直接显示的指引：按当前代理状态给出对应动作
            let guidance = match crate::net_proxy::detect() {
                Some(url) => format!(
                    "已经由代理 {url} 访问仍失败：请检查代理节点是否可用（可切换节点后重试）"
                ),
                None => "此网盘在国内网络下需要代理访问：请开启代理工具的「系统代理」或 TUN 模式，                         或设置环境变量 HTTPS_PROXY 后重试"
                    .to_owned(),
            };
            format!("换取令牌失败（{e}）——{guidance}")
        })?;
    let status = response.status();
    let value: Value = response.json().await.map_err(|e| {
        format!("换取令牌的响应无法解析（HTTP {}，{e}）", status.as_u16())
    })?;
    if let Some(error) = value.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let description = value.get("error_description").and_then(Value::as_str).unwrap_or_default();
        return Err(format!("授权服务拒绝了令牌交换：{error} {description}"));
    }
    let Some(refresh) = value.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        // Google 没带 prompt=consent 时可能不给 refresh token；这里 URL 已带，属于异常
        return Err("授权完成但没有返回 refresh token，请重新发起登录".to_owned());
    };
    Ok(TokenSet {
        access_token: value.get("access_token").and_then(Value::as_str).map(str::to_owned),
        refresh_token: refresh.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_rejects_unknown_kinds() {
        assert!(provider(DriveKind::Alipan).is_err());
        assert!(provider(DriveKind::Onedrive).is_ok());
        assert!(provider(DriveKind::Gdrive).is_ok());
    }

    #[test]
    fn authorize_urls_carry_required_params() {
        for kind in [DriveKind::Onedrive, DriveKind::Gdrive] {
            let url = authorize_url(kind, "abc123", None);
            assert!(url.contains("redirect_uri=http%3A"), "redirect 需要编码？实际：{url}");
        }
    }
}
