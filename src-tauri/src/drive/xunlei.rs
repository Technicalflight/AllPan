//! 迅雷云盘（网页版接口 pan.xunlei.com），凭据是账号和密码。
//!
//! 登录链路：captcha/init（App 通道 10 盐签名）→ v3/login（可能触发短信验证，
//! 触发时直接报错提示用户）→ sessionID → captcha/init → /v1/auth/signin/token
//! 换 access_token + refresh_token。
//!
//! 网页 API 的每个请求都要带 `X-Captcha-Token`：用网页通道（client_id Xqp0kJBXWhwaTpB6、
//! 9 盐 md5 链签名、token 只有 300 秒）现签现用，本地缓存 270 秒。
//! 401/unauthenticated 时用 refresh_token 走 /v1/auth/token 换新后重试一次。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Local;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, ShareRecord,
    UploadCtx, UploadProgress, now_time, public_url, share_session, TIME_FORMAT,
};
use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

const PAN_BASE: &str = "https://api-pan.xunlei.com";
const CAPTCHA_INIT_URL: &str = "https://xluser-ssl.xunlei.com/v1/shield/captcha/init";
const LOGIN_URL: &str = "https://xluser-ssl.xunlei.com/xluser.core.login/v3/login";
const SEND_SMS_URL: &str = "https://xluser-ssl.xunlei.com/xluser.core.login/v3/sendsms";
const SMS_LOGIN_URL: &str = "https://xluser-ssl.xunlei.com/xluser.core.login/v3/smslogin";
const TOKEN_URL: &str = "https://xluser-ssl.xunlei.com/v1/auth/signin/token";
const REFRESH_URL: &str = "https://xluser-ssl.xunlei.com/v1/auth/token";
const FILES_URL: &str = "https://api-pan.xunlei.com/drive/v1/files";
const SHARE_URL: &str = "https://api-pan.xunlei.com/drive/v1/share";
const SHARE_DETAIL_URL: &str = "https://api-pan.xunlei.com/drive/v1/share/detail";
const RESTORE_URL: &str = "https://api-pan.xunlei.com/drive/v1/share/restore";
const TASKS_URL: &str = "https://api-pan.xunlei.com/drive/v1/tasks";
const TRASH_URL: &str = "https://api-pan.xunlei.com/drive/v1/files:batchTrash";
/// 分享下载时转存副本的目录（下载完删除）
const TEMP_DIR_NAME: &str = "AllPan临时";
/// S3 分片下限 8 MiB，并按 9000 段上限自适应放大
const PART_SIZE_MIN: u64 = 8 * 1024 * 1024;
/// 迅雷对象存储的 S3 region 固定值
const S3_REGION: &str = "xunlei";
/// App 通道凭据（登录、换 token）
const APP_CLIENT_ID: &str = "Xp6vsxz_7IYVw2BB";
const APP_CLIENT_SECRET: &str = "Xp6vsy4tN9toTVdMSpomVdXpRmES";
const APP_CLIENT_VERSION: &str = "8.31.0.9726";
const APP_PACKAGE_NAME: &str = "com.xunlei.downloadprovider";
const APP_UA: &str = "ANDROID-com.xunlei.downloadprovider/8.31.0.9726 netWorkType/5G appid/40 \
deviceName/Xiaomi_M2004j7ac deviceModel/M2004J7AC OSVersion/12 protocolVersion/301";
const LOGIN_SDK_UA: &str = "android-ok-http-client/xl-acc-sdk/version-5.1.3.513006";
/// 网页通道凭据（pan API 的验证码）；浏览器导入的刷新令牌属于这一通道，刷新时要用它
pub(crate) const WEB_CLIENT_ID: &str = "Xqp0kJBXWhwaTpB6";
const WEB_CLIENT_VERSION: &str = "1.93.10";
const WEB_SIGN_HOST: &str = "pan.xunlei.com";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";
/// 网页验证码 token 的保守有效期：服务端 300s，提前 30 秒视为过期
const WEB_CAPTCHA_TTL: Duration = Duration::from_secs(270);
/// 网页通道 9 条盐，顺序敏感（来自网页版 public-key 链）
const WEB_CAPTCHA_SALTS: [&str; 9] = [
    "DVM8BRQfJWDsIE0JbH5GCUM0z0jU1yGymBTj4Eyloazv1F+w0G7ig",
    "T",
    "a1fUxfjOO1/dW++DpGupRgw9P93L",
    "aktKbp+/lQc3MvlMHIupt65LjAgJOL6ttMFvTKK+7+WKubSf9rT",
    "SB/ne9FQUnQmWz4Wuv9KqKfGOBOCUubpHpECxOHfD4hNoMclYA2Yq",
    "sOZFBQ8IMFy3OFjAIf/eA65iqFvS9TIKzLyrhiT6",
    "ZhJdLgL7MGh2GanboB0yk",
    "Osf",
    "v",
];
/// App 通道 10 条盐（登录用），顺序敏感
const APP_CAPTCHA_SALTS: [&str; 10] = [
    "9uJNVj/wLmdwKrJaVj/omlQ",
    "Oz64Lp0GigmChHMf/6TNfxx7O9PyopcczMsnf",
    "Eb+L7Ce+Ej48u",
    "jKY0",
    "ASr0zCl6v8W4aidjPK5KHd1Lq3t+vBFf41dqv5+fnOd",
    "wQlozdg6r1qxh0eRmt3QgNXOvSZO6q/GXK",
    "gmirk+ciAvIgA/cxUUCema47jr/YToixTT+Q6O",
    "5IiCoM9B1/788ntB",
    "P07JH0h6qoM6TSUAK2aL9T5s2QBVeY9JWvalf",
    "+oK0AN",
];
const PAGE_LIMIT: usize = 100;

pub struct Xunlei {
    http: reqwest::Client,
    /// 写回凭据用；刷新后的 refresh token 和设备标识要存下来，重启后才能直接续期
    account_id: String,
    /// 添加网盘时的原始凭据，写回时在它上面更新，账号密码保留着
    credentials: Credentials,
    /// 串行化刷新：并发请求同时过期时只刷新一次，避免拿同一个 refresh token 刷两次
    refreshing: tokio::sync::Mutex<()>,
    device_id: String,
    peer_id: String,
    access_token: Mutex<String>,
    refresh_token: Mutex<String>,
    /// 网页通道的验证码 token，按 action 分别缓存（token 和 action 绑定，混用会报验证码无效），
    /// 300 秒过期，缓存 270 秒
    web_captcha: Mutex<HashMap<String, (String, Instant)>>,
    /// 网页验证码被拒过、App 通道验证码可用后置 true，之后 pan 请求都走 App 通道
    app_channel: AtomicBool,
    /// 验证码 meta 里要带 JWT 的 sub
    user_id: Mutex<String>,
}

/// 设备指纹：peerID 是随机 32 位十六进制，devicesign = "div101.{id}{md5(sha1(id+包名+appid+appkey))}"
struct DeviceFingerprint {
    device_id: String,
    peer_id: String,
    device_sign: String,
}

impl DeviceFingerprint {
    fn generate() -> Self {
        let device_id = random_hex(32);
        let peer_id = random_hex(32);
        let base = format!("{device_id}{APP_PACKAGE_NAME}40{APP_KEY}");
        let sha1 = hex(&Sha1::digest(base.as_bytes()));
        let md5 = hex(&Md5::digest(sha1.as_bytes()));
        Self { device_id: device_id.clone(), peer_id, device_sign: format!("div101.{device_id}{md5}") }
    }
}

// devicesign 计算常量（与官方抓包一致）
const APP_KEY: &str = "34a062aaa22f906fca4fefe9fb3a3021";

impl Xunlei {
    pub async fn login(http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        let account = credentials.get("account").map(|s| s.trim()).filter(|s| !s.is_empty());
        let password = credentials.get("password").map(|s| s.as_str()).filter(|s| !s.is_empty());
        // 保存过 refresh token 的账号（短信登录或之前的会话）直接续期，不用重新登录
        let refresh = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        if let Some(refresh) = refresh {
            let stored_device = credentials.get("deviceId").map(|s| s.trim()).filter(|s| !s.is_empty());
            let Some(stored_device) = stored_device else {
                return Err(AppError::Auth("缺少设备标识，请删除后重新添加迅雷网盘".into()));
            };
            // 早期浏览器导入存的是 devicesign 整串（wdi10.<32hex><32hex>），剥出裸设备 id 自愈
            let device_id = web_devicesign_device_id(stored_device);
            let peer_id = credentials
                .get("peerId")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| random_hex(32));
            let drive = Self {
                http,
                account_id,
                credentials: credentials.clone(),
                refreshing: tokio::sync::Mutex::default(),
                device_id: device_id.to_owned(),
                peer_id,
                access_token: Mutex::default(),
                refresh_token: Mutex::default(),
                web_captcha: Mutex::default(),
            app_channel: AtomicBool::new(false),
                user_id: Mutex::default(),
            };
            *drive.refresh_token.lock().expect("token lock") = refresh.to_owned();
            // 浏览器导入的凭据带着还没过期的 access token：直接种子，不在导入瞬间消耗
            // 刷新令牌（网页端的刷新令牌是轮换制，刷新一次浏览器里存的那份就作废了）。
            // 种子已过期就直接刷新一次：失败会在导入时报错，而不是留一个点了才炸的账号
            let access_valid = match (
                credentials.get("accessToken").map(|s| s.trim()).filter(|s| !s.is_empty()),
                credentials.get("expiresAt").map(|s| s.trim()),
            ) {
                (Some(access), Some(expires_at)) => chrono::DateTime::parse_from_rfc3339(expires_at)
                    .map(|at| at > chrono::Utc::now())
                    .unwrap_or(false)
                    .then_some(access.to_owned()),
                _ => None,
            };
            if let Some(access) = access_valid {
                *drive.access_token.lock().expect("token lock") = access.clone();
                let user_id = credentials
                    .get("userId")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .or_else(|| jwt_sub(&access));
                if let Some(id) = user_id {
                    *drive.user_id.lock().expect("user lock") = id;
                }
                drive.save_credentials();
                return Ok(drive);
            }
            drive.refresh_tokens().await?;
            return Ok(drive);
        }
        let (Some(account), Some(password)) = (account, password) else {
            return Err(AppError::Invalid("请填写迅雷的账号和密码".into()));
        };
        let fingerprint = DeviceFingerprint::generate();
        let drive = Self {
            http,
            account_id,
            credentials: credentials.clone(),
            refreshing: tokio::sync::Mutex::default(),
            device_id: fingerprint.device_id.clone(),
            peer_id: fingerprint.peer_id.clone(),
            access_token: Mutex::default(),
            refresh_token: Mutex::default(),
            web_captcha: Mutex::default(),
            app_channel: AtomicBool::new(false),
            user_id: Mutex::default(),
        };

        // 1. App 通道验证码（登录用，10 盐签名，meta 带 username）
        let captcha = app_captcha(
            &drive.http,
            &fingerprint.device_id,
            "POST:/xluser.core.login/v3/login",
            account,
            "",
        )
        .await?;
        // 2. 密码登录（可能触发短信验证 → 返回 SmsRequired，前端切到验证码登录）
        let login_result: LoginResponse = drive
            .http
            .post(LOGIN_URL)
            .header(reqwest::header::USER_AGENT, LOGIN_SDK_UA)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&json!({
                "protocolVersion": "301",
                "sequenceNo": random_sequence(),
                "platformVersion": "10",
                "isCompressed": "0",
                "appid": "40",
                "clientVersion": "25.0.5.25",
                "peerID": fingerprint.peer_id.clone(),
                "appName": format!("ANDROID-{APP_PACKAGE_NAME}"),
                "sdkVersion": "513006",
                "devicesign": fingerprint.device_sign,
                "netWorkType": "WIFI",
                "providerName": "NONE",
                "deviceModel": "M2004J7AC",
                "deviceName": "Xiaomi_M2004j7ac",
                "OSVersion": "12",
                "userName": account,
                "passWord": password,
                "verifyKey": "",
                "verifyCode": "",
                "isMd5Pwd": "0",
                "captchaToken": captcha,
            }))
            .send()
            .await?
            .json()
            .await?;
        if login_result.error_code.as_deref() != Some("0")
            && login_result.error.as_deref() != Some("success")
        {
            if login_result.need_sms() {
                return Err(AppError::SmsRequired(
                    "迅雷要求这次登录做短信验证，已切换到验证码登录，发送验证码即可继续".into(),
                ));
            }
            let message = login_result
                .error_desc
                .or(login_result.error_description)
                .unwrap_or_else(|| "账号或密码错误".into());
            return Err(AppError::Invalid(message));
        }
        let session_id = login_result
            .session_id
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("登录成功但没有拿到会话 ID".into()))?;
        *drive.user_id.lock().expect("user lock") = login_result.user_id.unwrap_or_default();

        // 3. sessionID 换 access/refresh token
        let (access, refresh) = exchange_session_token(&drive.http, &fingerprint.device_id, &session_id, account)
            .await?;
        *drive.access_token.lock().expect("token lock") = access;
        *drive.refresh_token.lock().expect("token lock") = refresh;
        // 存下 refresh token 和这台"设备"，重启后直接续期；否则每次都走密码登录，
        // 还换一个新设备指纹，很容易被要求短信验证
        drive.save_credentials();
        Ok(drive)
    }

    /// 把最新的 refresh token 和设备标识写回凭据；写失败只记日志，不影响这次使用
    fn save_credentials(&self) {
        let refresh = self.refresh_token.lock().expect("token lock").clone();
        if refresh.is_empty() {
            return;
        }
        let mut credentials = self.credentials.clone();
        credentials.insert("refreshToken".to_owned(), refresh);
        credentials.insert("deviceId".to_owned(), self.device_id.clone());
        credentials.insert("peerId".to_owned(), self.peer_id.clone());
        if let Err(e) = secrets::save(&self.account_id, &credentials) {
            eprintln!("[allpan] 迅雷新令牌保存失败，重启后可能需要重新登录：{e}");
        }
    }

    /// 服务端判定 token 失效时调用；并发请求同时失败时只有第一个会真正刷新
    async fn renew(&self, stale: &str) -> Result<()> {
        let _guard = self.refreshing.lock().await;
        if self.access_token() == stale {
            self.refresh_tokens().await?;
        }
        Ok(())
    }

    fn access_token(&self) -> String {
        self.access_token.lock().expect("token lock").clone()
    }

    /// pan API 请求的公共头
    fn pan_headers(&self, builder: reqwest::RequestBuilder, captcha: &str) -> reqwest::RequestBuilder {
        builder
            .header(reqwest::header::USER_AGENT, WEB_UA)
            .header(reqwest::header::ORIGIN, "https://pan.xunlei.com")
            .header(reqwest::header::REFERER, "https://pan.xunlei.com/")
            .header("Authorization", format!("Bearer {}", self.access_token()))
            .header("X-Device-Id", self.device_id.clone())
            .header("X-Client-Version", APP_CLIENT_VERSION)
            .header("X-Peer-Id", self.peer_id.clone())
            .header("X-Captcha-Token", captcha)
    }

    /// 网页通道验证码：9 盐 md5 链签名，本地现签现用，缓存 270 秒
    async fn web_captcha(&self, action: &str) -> Result<String> {
        if let Some((token, at)) = self.web_captcha.lock().expect("captcha lock").get(action).cloned()
            && at > Instant::now()
        {
            return Ok(token);
        }
        let ts = chrono::Utc::now().timestamp_millis();
        let captcha_sign = web_captcha_sign(&self.device_id, ts);
        let user_id = self.user_id.lock().expect("user lock").clone();
        let response = self
            .http
            .post(CAPTCHA_INIT_URL)
            .header(reqwest::header::ACCEPT, "*/*")
            .header(reqwest::header::CONTENT_TYPE, "text/plain;charset=UTF-8")
            .header(reqwest::header::ORIGIN, "https://pan.xunlei.com")
            .header(reqwest::header::REFERER, "https://pan.xunlei.com/")
            .header(reqwest::header::USER_AGENT, WEB_UA)
            .json(&json!({
                "client_id": WEB_CLIENT_ID,
                "action": action,
                "device_id": self.device_id,
                "meta": {
                    "username": "",
                    "phone_number": "",
                    "email": "",
                    "package_name": WEB_SIGN_HOST,
                    "client_version": WEB_CLIENT_VERSION,
                    "captcha_sign": captcha_sign,
                    "timestamp": ts.to_string(),
                    "user_id": user_id,
                },
            }))
            .send()
            .await?;
        let value: Value = response.json().await?;
        captcha_challenge(&value, "网页", action)?;
        let token = value
            .get("captcha_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到网页验证码凭据（签名可能被轮换）".into()))?
            .to_owned();
        self.web_captcha
            .lock()
            .expect("captcha lock")
            .insert(action.to_owned(), (token.clone(), Instant::now() + WEB_CAPTCHA_TTL));
        Ok(token)
    }

    /// pan API 请求：Bearer + 设备头 + 网页验证码；401 时刷新 token 重试一次。
    /// make 在重试时重新构造请求（RequestBuilder 一次性）
    async fn pan<T: DeserializeOwned>(
        &self,
        make: impl Fn() -> reqwest::RequestBuilder,
        action: &str,
    ) -> Result<T> {
        let stale = self.access_token();
        let mut value = self.pan_send(&make, action).await?;
        // access_token 过期：refresh_token 换新 → 新验证码 → 重试一次
        if value.get("error").and_then(Value::as_str) == Some("unauthenticated") {
            self.renew(&stale).await?;
            value = self.pan_send(&make, action).await?;
        }
        Self::check(&value)?;
        Ok(serde_json::from_value(value)?)
    }

    /// 发一次 pan 请求。默认带网页通道验证码；被拒（上传建任务时会严格校验验证码和
    /// token 是否同一 client）就改用 App 通道验证码 + App 请求头重发，成功后之后都走 App 通道
    async fn pan_send(&self, make: &impl Fn() -> reqwest::RequestBuilder, action: &str) -> Result<Value> {
        if !self.app_channel.load(Ordering::Relaxed) {
            let captcha = self.web_captcha(action).await?;
            let value = Self::parse_response(self.pan_headers(make(), &captcha).send().await?).await?;
            if !Self::captcha_rejected(&value) {
                return Ok(value);
            }
            eprintln!("[allpan] 迅雷网页验证码被拒（{action}），改用 App 通道验证码重试：{value}");
            self.web_captcha.lock().expect("captcha lock").remove(action);
        }
        let captcha = self.app_pan_captcha(action).await?;
        let value = Self::parse_response(self.app_pan_headers(make(), &captcha).send().await?).await?;
        if Self::captcha_rejected(&value) {
            eprintln!("[allpan] 迅雷 App 通道验证码也被拒（{action}）：{value}");
            self.web_captcha.lock().expect("captcha lock").remove(&format!("app|{action}"));
        } else if !self.app_channel.swap(true, Ordering::Relaxed) {
            eprintln!("[allpan] 迅雷 App 通道验证码可用，之后的请求都改走 App 通道");
        }
        Ok(value)
    }

    /// App 通道验证码（meta 带 user_id），和网页验证码共用缓存，键加 "app|" 前缀
    async fn app_pan_captcha(&self, action: &str) -> Result<String> {
        let key = format!("app|{action}");
        if let Some((token, at)) = self.web_captcha.lock().expect("captcha lock").get(&key).cloned()
            && at > Instant::now()
        {
            return Ok(token);
        }
        let user_id = self.user_id.lock().expect("user lock").clone();
        let token = app_captcha(&self.http, &self.device_id, action, "", &user_id).await?;
        self.web_captcha
            .lock()
            .expect("captcha lock")
            .insert(key, (token.clone(), Instant::now() + WEB_CAPTCHA_TTL));
        Ok(token)
    }

    /// App 通道的 pan 请求头：client id / 版本和 access_token 的签发方一致
    fn app_pan_headers(&self, builder: reqwest::RequestBuilder, captcha: &str) -> reqwest::RequestBuilder {
        builder
            .header(reqwest::header::USER_AGENT, APP_UA)
            .header("Authorization", format!("Bearer {}", self.access_token()))
            .header("X-Client-Id", APP_CLIENT_ID)
            .header("X-Device-Id", self.device_id.clone())
            .header("X-Client-Version", APP_CLIENT_VERSION)
            .header("X-Peer-Id", self.peer_id.clone())
            .header("X-Captcha-Token", captcha)
    }

    async fn parse_response(response: reqwest::Response) -> Result<Value> {
        let status = response.status();
        let bytes = response.bytes().await?;
        serde_json::from_slice(&bytes).map_err(|_| {
            if status.is_success() {
                AppError::Api("迅雷返回了无法识别的内容".into())
            } else {
                AppError::Api(format!("迅雷请求失败（HTTP {status}）"))
            }
        })
    }

    /// 验证码无效 / 过期（error 一般是 captcha_invalid，error_code 9 或 4002）
    fn captcha_rejected(value: &Value) -> bool {
        let error = value.get("error").and_then(Value::as_str).unwrap_or_default();
        let description = value.get("error_description").and_then(Value::as_str).unwrap_or_default();
        error.starts_with("captcha") || description.contains("验证码")
    }

    fn check(value: &Value) -> Result<()> {
        if value.get("error").and_then(Value::as_str).is_some_and(|e| !e.is_empty() && e != "success") {
            let message = value
                .get("error_description")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| value.get("error").and_then(Value::as_str).unwrap_or("迅雷接口返回错误"));
            return Err(AppError::Api(message.to_owned()));
        }
        Ok(())
    }

    /// refresh_token 换新 access/refresh；浏览器导入的令牌属于网页通道，用它的 client 刷新
    async fn refresh_tokens(&self) -> Result<()> {
        let refresh_token = self.refresh_token.lock().expect("token lock").clone();
        if refresh_token.is_empty() {
            return Err(AppError::Auth("没有保存的刷新令牌，请重新添加网盘".into()));
        }
        let client_id = self
            .credentials
            .get("clientId")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(APP_CLIENT_ID);
        // 网页通道不传 client_secret（实测可刷新）；App 通道才需要
        let mut payload = json!({
            "client_id": client_id,
            "refresh_token": refresh_token,
            "grant_type": "refresh_token",
        });
        if client_id == APP_CLIENT_ID {
            payload["client_secret"] = json!(APP_CLIENT_SECRET);
        }
        let response = self
            .http
            .post(REFRESH_URL)
            .header(reqwest::header::USER_AGENT, APP_UA)
            .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Client-Id", client_id)
            .header("X-Device-Id", self.device_id.as_str())
            .header("X-Client-Version", APP_CLIENT_VERSION)
            .json(&payload)
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        // 把服务端的真实原因透传出来；invalid_grant 多半是刷新令牌已被轮换/吊销
        // （网页端令牌轮换制：用过一次，浏览器里存的那份就失效了）。不回显 description，
        // 里面会带令牌本身
        if let Some(error) = value.get("error").and_then(Value::as_str)
            && !error.is_empty()
            && error != "success"
        {
            let hint = if client_id != APP_CLIENT_ID {
                "网页端登录态可能已在浏览器里刷新过：重新打开 pan.xunlei.com 后再次导入，或删除后用账号密码登录"
            } else {
                "请删除后重新添加迅雷网盘"
            };
            return Err(AppError::Auth(format!("迅雷刷新登录态失败（{error}）：{hint}")));
        }
        let tokens: TokenResponse = serde_json::from_value(value).map_err(|e| {
            AppError::Internal(format!("迅雷刷新登录态的响应无法识别（HTTP {status}，{e}）"))
        })?;
        let access = tokens
            .access_token
            .or(tokens.access_token_alt)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| AppError::Auth("迅雷刷新登录态失败：没有返回 access token，请重新添加网盘".into()))?;
        // 用刷新令牌恢复登录时 user_id 原本一直是空的；验证码 meta 不带 user_id，
        // 读接口不在意，上传建任务会判“验证码无效”
        let user_id = tokens
            .sub
            .filter(|s| !s.is_empty())
            .or(tokens.user_id.filter(|s| !s.is_empty()))
            .or_else(|| jwt_sub(&access));
        match user_id {
            Some(id) => *self.user_id.lock().expect("user lock") = id,
            None => eprintln!("[allpan] 迅雷刷新令牌的返回里没有用户 ID，上传可能会报验证码无效"),
        }
        *self.access_token.lock().expect("token lock") = access;
        if let Some(refresh) = tokens.refresh_token.filter(|t| !t.is_empty()) {
            *self.refresh_token.lock().expect("token lock") = refresh;
        }
        // 轮换后的 refresh token 立刻回写凭据，重启后才能继续续期
        self.save_credentials();
        // 换新后验证码缓存作废
        self.web_captcha.lock().expect("captcha lock").clear();
        Ok(())
    }

    /// 文件元数据要带进删除请求，从 fid 里拆不出来时给占位
    /// 文件列表分页；trashed 为 true 时列回收站
    async fn list_dir_page(
        &self,
        parent_id: &str,
        page_token: &str,
        trashed: bool,
    ) -> Result<(Vec<Entry>, String)> {
        let filters = json!({ "trashed": { "eq": trashed } }).to_string();
        let url = format!(
            "{FILES_URL}?parent_id={parent}&page_token={token}&limit={PAGE_LIMIT}\
             &with_audit=true&filters={filters}&thumbnail_size=SIZE_SMALL",
            parent = enc(parent_id),
            token = enc(page_token),
            filters = enc(&filters),
        );
        let page: ListData = self.pan(|| self.http.get(url.clone()), "GET:/drive/v1/files").await?;
        Ok((page.files, page.next_page_token.unwrap_or_default()))
    }

    async fn list_dir(&self, parent_id: &str) -> Result<Vec<Entry>> {
        self.list_dir_filtered(parent_id, false).await
    }

    async fn list_dir_filtered(&self, parent_id: &str, trashed: bool) -> Result<Vec<Entry>> {
        let mut items = Vec::new();
        let mut token = String::new();
        for page in 1usize.. {
            super::check_page(page)?;
            let (mut files, next) = self.list_dir_page(parent_id, &token, trashed).await?;
            items.append(&mut files);
            if next.is_empty() {
                break;
            }
            token = next;
        }
        Ok(items)
    }

    /// 确保临时转存目录存在，返回它的 id
    async fn ensure_temp_dir(&self) -> Result<String> {
        for entry in self.list_dir("").await? {
            if entry.kind.as_deref() == Some("drive#folder") && entry.name == TEMP_DIR_NAME {
                return Ok(entry.id);
            }
        }
        let created: FolderCreated = self
            .pan(
                || self.http.post(FILES_URL).json(&json!({
                    "kind": "drive#folder",
                    "name": TEMP_DIR_NAME,
                    "parent_id": "",
                    "space": "",
                })),
                "POST:/drive/v1/files",
            )
            .await?;
        created
            .id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到临时目录的 ID".into()))
    }

    /// 转存分享文件到 target 目录，按 fids 顺序返回转存后的新文件 id
    async fn restore_share(
        &self,
        share_id: &str,
        pass_code_token: &str,
        target: &str,
        fids: &[String],
    ) -> Result<Vec<String>> {
        let body = json!({
            "share_id": share_id,
            "pass_code_token": pass_code_token,
            "parent_id": target,
            "ancestor_ids": [],
            "file_ids": fids,
            "specify_parent_id": true,
        });
        let data: Value = self
            .pan(|| self.http.post(RESTORE_URL).json(&body), "POST:/drive/v1/share/restore")
            .await?;
        // 异步任务时轮询到完成（最多 30 次 × 1 秒）；失败、取消和超时都要报出来，
        // 不然界面会显示转存成功，临时转存取下载地址的下一步也会莫名失败
        let mut finished: Option<Value> = None;
        if let Some(task_id) = data.get("task_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let action = format!("GET:/drive/v1/tasks/{task_id}");
            let url = format!("{TASKS_URL}/{task_id}?type=share");
            for _ in 0..30 {
                let task: Value = self.pan(|| self.http.get(url.clone()), &action).await?;
                let status = task
                    .get("phase")
                    .and_then(Value::as_str)
                    .or_else(|| task.get("status").and_then(Value::as_str))
                    .unwrap_or_default();
                match status {
                    "PHASE_TYPE_COMPLETE" => {
                        finished = Some(task);
                        break;
                    }
                    "PHASE_TYPE_ERROR" | "PHASE_TYPE_CANCELED" => {
                        let message = task
                            .get("message")
                            .and_then(Value::as_str)
                            .filter(|m| !m.is_empty())
                            .unwrap_or(if status == "PHASE_TYPE_ERROR" { "任务失败" } else { "任务已取消" });
                        return Err(AppError::Api(format!("迅雷转存失败：{message}")));
                    }
                    _ => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            }
            if finished.is_none() {
                return Err(AppError::Api("迅雷转存仍在后台进行，请稍后刷新目录查看".into()));
            }
        }
        // params.trace_file_ids 是 JSON 字符串：{"分享文件id":"转存后新id"}；
        // 异步任务的映射在任务结果里，同步完成的在 restore 响应里
        let trace = finished
            .as_ref()
            .and_then(|t| t.pointer("/params/trace_file_ids"))
            .or_else(|| data.pointer("/params/trace_file_ids"))
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<serde_json::Map<String, Value>>(s).ok())
            .unwrap_or_default();
        Ok(fids
            .iter()
            .map(|fid| {
                trace
                    .get(fid)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect())
    }

    /// 彻底删除（清理临时转存副本用，不进回收站）
    async fn batch_delete(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        self.pan::<Value>(
            || self
                .http
                .post(format!("{FILES_URL}:batchDelete"))
                .json(&json!({ "ids": fids, "space": "" })),
            "POST:/drive/v1/files:batchDelete",
        )
        .await?;
        Ok(())
    }

    /// 上传一个文件，返回文件 id。先算 gcid 秒传判定，未命中再走 S3 分片直传
    async fn upload_file(
        &self,
        parent_fid: &str,
        name: &str,
        src: &Path,
        size: u64,
        ctx: &UploadCtx,
    ) -> Result<String> {
        // gcid：256 KiB 起、随大小指数放大（上限 2 MiB）分块各算 SHA1，
        // 把这些 SHA1 的原始字节拼起来再整体算一次 SHA1，转大写十六进制
        let mut block = 0x40000u64;
        while size / block > 0x200 && block < 0x200000 {
            block *= 2;
        }
        let mut concat = Vec::with_capacity(20 * size.div_ceil(block) as usize);
        let mut file = tokio::fs::File::open(src).await?;
        let mut hashed = 0u64;
        for index in 0..size.div_ceil(block) {
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let mut buf = vec![0u8; (size.min((index + 1) * block) - index * block) as usize];
            file.seek(std::io::SeekFrom::Start(index * block)).await?;
            file.read_exact(&mut buf).await?;
            concat.extend_from_slice(&Sha1::digest(&buf));
            hashed += buf.len() as u64;
            (ctx.progress)(UploadProgress::Hashing(hashed));
        }
        let gcid = hex(&Sha1::digest(&concat)).to_uppercase();

        let parent = parent_id(parent_fid);
        let body = json!({
            "kind": "drive#file",
            "parent_id": parent,
            "name": name,
            "size": size,
            "hash": gcid,
            "upload_type": "UPLOAD_TYPE_RESUMABLE",
            "space": "",
        });
        let task: Value = self
            .pan(|| self.http.post(FILES_URL).json(&body), "POST:/drive/v1/files")
            .await?;
        let file_id = task
            .pointer("/file/id")
            .and_then(Value::as_str)
            .or_else(|| task.get("id").and_then(Value::as_str))
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("上传任务没有返回文件 ID".into()))?
            .to_owned();
        let params = task.pointer("/resumable/params");
        // params 为空 = 服务端已有同 hash 文件，秒传命中
        match params.filter(|p| p.as_object().is_some_and(|o| !o.is_empty())) {
            None => {
                (ctx.progress)(UploadProgress::Uploading(size));
            }
            Some(params) => {
                let s3 = S3Params {
                    endpoint: json_str(params, "endpoint"),
                    bucket: json_str(params, "bucket"),
                    key: json_str(params, "key"),
                    access_key: json_str(params, "access_key_id"),
                    secret_key: json_str(params, "access_key_secret"),
                    security_token: json_str(params, "security_token"),
                };
                if s3.endpoint.is_empty()
                    || s3.bucket.is_empty()
                    || s3.key.is_empty()
                    || s3.access_key.is_empty()
                    || s3.secret_key.is_empty()
                {
                    return Err(AppError::Api("上传凭据不完整，无法直传".into()));
                }
                self.s3_multipart(&s3, src, size, ctx).await?;
            }
        }
        Ok(file_id)
    }

    /// S3 V4 直传：≤ 分片大小时单段 PUT，否则 initiate → PUT 分片 → complete；
    /// 失败或取消时中止上传任务
    async fn s3_multipart(&self, s3: &S3Params, src: &Path, size: u64, ctx: &UploadCtx) -> Result<()> {
        let rest = s3
            .endpoint
            .split_once("://")
            .map(|(_, r)| r)
            .unwrap_or(&s3.endpoint);
        let host = rest.trim_end_matches('/').split('/').next().unwrap_or_default();
        let host = if host.starts_with(&format!("{}.", s3.bucket)) {
            host.to_owned()
        } else {
            format!("{}.{}", s3.bucket, host)
        };
        let origin = format!("https://{host}");
        let path = format!("/{}", s3.key.split('/').map(s3_escape).collect::<Vec<_>>().join("/"));
        let part_size = PART_SIZE_MIN.max(size.div_ceil(9000));
        let mut file = tokio::fs::File::open(src).await?;

        if size <= part_size {
            let body = read_range(&mut file, 0, size).await?;
            let response = self
                .s3_request(s3, &origin, &path, reqwest::Method::PUT, &[], body)
                .await?;
            let status = response.status();
            let text = response.text().await?;
            if !status.is_success() || xml_has_error(&text) {
                return Err(AppError::Api(format!("上传失败（HTTP {status}）")));
            }
            (ctx.progress)(UploadProgress::Uploading(size));
            return Ok(());
        }

        let initiated = self
            .s3_request(
                s3,
                &origin,
                &path,
                reqwest::Method::POST,
                &[("uploads", "")],
                Vec::new(),
            )
            .await?;
        let status = initiated.status();
        let text = initiated.text().await?;
        if !status.is_success() || xml_has_error(&text) {
            return Err(AppError::Api(format!("创建分片上传任务失败（HTTP {status}）")));
        }
        let upload_id = xml_value(&text, "UploadId");
        if upload_id.is_empty() {
            return Err(AppError::Api("没有拿到分片上传任务 ID".into()));
        }

        let mut etags: Vec<String> = Vec::new();
        let mut offset = 0u64;
        let mut outcome = Ok(());
        while offset < size {
            if ctx.cancel.is_cancelled() {
                outcome = Err(AppError::Cancelled);
                break;
            }
            let stop = size.min(offset + part_size);
            let body = read_range(&mut file, offset, stop).await?;
            let part_number = (etags.len() + 1).to_string();
            let query = [("partNumber", part_number.as_str()), ("uploadId", upload_id.as_str())];
            let response = self
                .s3_request(s3, &origin, &path, reqwest::Method::PUT, &query, body)
                .await?;
            let status = response.status();
            let etag = response
                .headers()
                .get("ETag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            if !status.is_success() || etag.is_empty() {
                outcome = Err(AppError::Api(format!(
                    "上传分片 {} 失败（HTTP {status}）",
                    etags.len() + 1
                )));
                break;
            }
            etags.push(etag);
            offset = stop;
            (ctx.progress)(UploadProgress::Uploading(offset));
        }

        match outcome {
            Ok(()) => {
                let body = complete_xml(&etags).into_bytes();
                let response = self
                    .s3_request(s3, &origin, &path, reqwest::Method::POST, &[("uploadId", upload_id.as_str())], body)
                    .await?;
                let status = response.status();
                let text = response.text().await?;
                if !status.is_success() || xml_has_error(&text) {
                    return Err(AppError::Api(format!("合并分片失败（HTTP {status}）")));
                }
                (ctx.progress)(UploadProgress::Uploading(size));
                Ok(())
            }
            failed => {
                // 中止任务，失败忽略
                let _ = self
                    .s3_request(s3, &origin, &path, reqwest::Method::DELETE, &[("uploadId", upload_id.as_str())], Vec::new())
                    .await;
                failed
            }
        }
    }

    /// 带签名头发一个 S3 请求（body 已读进内存：分片 ≤ 上百 MiB，控制请求是空/XML）
    async fn s3_request(
        &self,
        s3: &S3Params,
        origin: &str,
        path: &str,
        method: reqwest::Method,
        query: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<reqwest::Response> {
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let payload_hash = hex(&Sha256::digest(&body));
        let canonical_query = {
            let mut parts: Vec<String> = query
                .iter()
                .map(|(k, v)| format!("{}={}", s3_escape(k), s3_escape(v)))
                .collect();
            parts.sort();
            parts.join("&")
        };
        let headers = s3_sign(
            s3,
            method.as_str(),
            &canonical_query,
            path,
            &payload_hash,
            &stamp,
        );
        let url = if canonical_query.is_empty() {
            format!("{origin}{path}")
        } else {
            format!("{origin}{path}?{canonical_query}")
        };
        let mut request = self.http.request(method, &url);
        for (name, value) in &headers {
            request = request.header(*name, value);
        }
        request
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(body)
            .send()
            .await
            .map_err(Into::into)
    }
}

fn enc(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// S3 直传的临时凭据
struct S3Params {
    endpoint: String,
    bucket: String,
    key: String,
    access_key: String,
    secret_key: String,
    security_token: String,
}

/// S3 V4 签名：待签串 = 方法\n路径\n查询\n规范头\nsigned\npayload 哈希，
/// HMAC-SHA256 链逐层派生密钥。返回要加到请求上的头
fn s3_sign(
    s3: &S3Params,
    method: &str,
    canonical_query: &str,
    path: &str,
    payload_hash: &str,
    stamp: &str,
) -> Vec<(&'static str, String)> {
    let date = &stamp[..8];
    let rest = s3.endpoint.split_once("://").map(|(_, r)| r).unwrap_or(&s3.endpoint);
    let endpoint_host = rest.trim_end_matches('/').split('/').next().unwrap_or_default();
    let host = if endpoint_host.starts_with(&format!("{}.", s3.bucket)) {
        endpoint_host.to_owned()
    } else {
        format!("{}.{}", s3.bucket, endpoint_host)
    };
    let mut signed_headers = vec![
        ("host", host.clone()),
        ("x-amz-content-sha256", payload_hash.to_owned()),
        ("x-amz-date", stamp.to_owned()),
    ];
    if !s3.security_token.is_empty() {
        signed_headers.push(("x-amz-security-token", s3.security_token.clone()));
    }
    let names = signed_headers.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(";");
    let canonical_headers = signed_headers
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let canonical =
        format!("{method}\n{path}\n{canonical_query}\n{canonical_headers}\n{names}\n{payload_hash}");
    let scope = format!("{date}/{S3_REGION}/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let mac = |key: &[u8], data: &[u8]| {
        let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC 密钥长度无效");
        m.update(data);
        m.finalize().into_bytes().to_vec()
    };
    let mut key = mac(format!("AWS4{}", s3.secret_key).as_bytes(), date.as_bytes());
    key = mac(&key, S3_REGION.as_bytes());
    key = mac(&key, b"s3");
    key = mac(&key, b"aws4_request");
    let signature = hex(&mac(&key, to_sign.as_bytes()));
    let mut headers = vec![
        (
            "Authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
                s3.access_key
            ),
        ),
        ("x-amz-content-sha256", payload_hash.to_owned()),
        ("x-amz-date", stamp.to_owned()),
    ];
    if !s3.security_token.is_empty() {
        headers.push(("x-amz-security-token", s3.security_token.clone()));
    }
    headers
}

/// RFC 3986 unreserved 编码（S3 路径段/查询值）
const RFC3986: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn s3_escape(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, RFC3986).to_string()
}

async fn read_range(file: &mut tokio::fs::File, start: u64, end: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; (end - start) as usize];
    file.seek(std::io::SeekFrom::Start(start)).await?;
    file.read_exact(&mut buf).await?;
    Ok(buf)
}

/// complete 请求的 XML body
fn complete_xml(etags: &[String]) -> String {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (index, etag) in etags.iter().enumerate() {
        xml.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
            index + 1,
            xml_escape(etag)
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_has_error(body: &str) -> bool {
    body.contains("<Error")
}

/// 取 XML 里第一个 `<tag>…</tag>` 的文本并反转义
fn xml_value(body: &str, tag: &str) -> String {
    let start = match body.find(&format!("<{tag}>")) {
        Some(i) => i + tag.len() + 2,
        None => return String::new(),
    };
    let end = match body[start..].find(&format!("</{tag}>")) {
        Some(i) => start + i,
        None => return String::new(),
    };
    body[start..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn json_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn random_sequence() -> String {
    let mut buf = [0u8; 8];
    getrandom::fill(&mut buf).expect("系统随机源不可用");
    (u64::from_le_bytes(buf) % 89_999_999 + 10_000_000).to_string()
}

fn random_hex(len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).expect("系统随机源不可用");
    buf.iter().map(|b| HEX[(b % 16) as usize] as char).collect()
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// App 通道签名：raw = client_id + version + package_name + device_id + ts → 10 层 md5(raw + salt)，前缀 "1."
fn app_captcha_sign(device_id: &str, ts: &str) -> String {
    let mut h = format!("{APP_CLIENT_ID}{APP_CLIENT_VERSION}{APP_PACKAGE_NAME}{device_id}{ts}");
    for salt in APP_CAPTCHA_SALTS {
        h = hex(&Md5::digest(format!("{h}{salt}").as_bytes()));
    }
    format!("1.{h}")
}

/// App 通道验证码：10 盐 md5 链签名，meta 带 username
async fn app_captcha(http: &reqwest::Client, device_id: &str, action: &str, username: &str, user_id: &str) -> Result<String> {
    let ts = chrono::Utc::now().timestamp_millis().to_string();
    let captcha_sign = app_captcha_sign(device_id, &ts);
    let response = http
        .post(CAPTCHA_INIT_URL)
        .header(reqwest::header::USER_AGENT, APP_UA)
        .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("X-Client-Id", APP_CLIENT_ID)
        .header("X-Device-Id", device_id)
        .header("X-Client-Version", APP_CLIENT_VERSION)
        .json(&json!({
            "action": action,
            "captcha_token": "",
            "client_id": APP_CLIENT_ID,
            "device_id": device_id,
            "meta": {
                "username": username,
                "client_version": APP_CLIENT_VERSION,
                "package_name": APP_PACKAGE_NAME,
                "timestamp": ts,
                "captcha_sign": captcha_sign,
                "user_id": user_id,
            },
            "redirect_uri": "xlaccsdk01://xunlei.com/callback?state=harbor",
        }))
        .send()
        .await?;
    let value: Value = response.json().await?;
    captcha_challenge(&value, "App", action)?;
    let token = value
        .get("captcha_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("没有拿到迅雷验证码凭据".into()))?;
    Ok(token.to_owned())
}

/// 验证码申请的结果检查。写操作（如上传建任务）打印完整返回，方便排查；
/// 返回里带 url 表示迅雷风控要求人机验证，这时拿到的 captcha_token 是未验证的，直接用会报“验证码无效”
fn captcha_challenge(value: &Value, channel: &str, action: &str) -> Result<()> {
    if !action.starts_with("GET:") {
        eprintln!("[allpan] 迅雷{channel}验证码申请（{action}）返回：{value}");
    }
    if let Some(url) = value.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) {
        return Err(AppError::Api(format!(
            "迅雷要求人机验证（{action}），请在浏览器打开下面的链接完成验证后重试：{url}"
        )));
    }
    Ok(())
}

/// sessionID 换 access/refresh token（换 token 的验证码走 App 通道）
async fn exchange_session_token(
    http: &reqwest::Client,
    device_id: &str,
    session_id: &str,
    username: &str,
) -> Result<(String, String)> {
    let captcha = app_captcha(http, device_id, "POST:/auth/signin/token", username, "").await?;
    let tokens: TokenResponse = http
        .post(TOKEN_URL)
        .header(reqwest::header::USER_AGENT, APP_UA)
        .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("X-Client-Id", APP_CLIENT_ID)
        .header("X-Device-Id", device_id)
        .header("X-Client-Version", APP_CLIENT_VERSION)
        .header("X-Captcha-Token", captcha)
        .json(&json!({
            "client_id": APP_CLIENT_ID,
            "client_secret": APP_CLIENT_SECRET,
            "provider": "access_end_point_token",
            "signin_token": session_id,
        }))
        .send()
        .await?
        .json()
        .await?;
    let access = tokens
        .access_token
        .or(tokens.access_token_alt)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AppError::Auth("登录成功但没有拿到访问令牌".into()))?;
    let refresh = tokens.refresh_token.unwrap_or_default();
    Ok((access, refresh))
}

/// 短信登录的中间状态：发码后前端原样传回 verify
#[derive(serde::Serialize)]
pub struct SmsSession {
    pub mobile: String,
    pub device_id: String,
    pub peer_id: String,
    pub device_sign: String,
    pub credit_key: String,
    pub token: String,
}

/// 短信登录专用请求体（官方 app 抓包：clientVersion 8.31.0.9726 / sdkVersion 231500）
fn sms_login_body(
    fingerprint: &DeviceFingerprint,
    client_version: &str,
    sdk_version: &str,
    credit_key: &str,
) -> serde_json::Map<String, Value> {
    json!({
        "protocolVersion": "301",
        "sequenceNo": random_sequence(),
        "platformVersion": "10",
        "isCompressed": "0",
        "appid": "40",
        "clientVersion": client_version,
        "peerID": fingerprint.peer_id.clone(),
        "appName": format!("ANDROID-{APP_PACKAGE_NAME}"),
        "sdkVersion": sdk_version,
        "devicesign": fingerprint.device_sign.clone(),
        "netWorkType": "WIFI",
        "providerName": "NONE",
        "deviceModel": "M2004J7AC",
        "deviceName": "Xiaomi_M2004j7ac",
        "OSVersion": "12",
        "creditkey": credit_key,
        "hl": "zh-CN",
    })
    .as_object()
    .expect("登录请求体是对象")
    .clone()
}

/// 发送短信验证码，返回会话给 verify_sms
pub async fn send_sms(http: &reqwest::Client, mobile: &str) -> Result<SmsSession> {
    if mobile.trim().is_empty() {
        return Err(AppError::Invalid("请填写手机号".into()));
    }
    const SMS_CLIENT_VERSION: &str = "8.31.0.9726";
    const SMS_SDK_VERSION: &str = "231500";
    const SMS_SDK_UA: &str = "android-ok-http-client/xl-acc-sdk/version-5.0.12.512000";
    let fingerprint = DeviceFingerprint::generate();
    let mut body = sms_login_body(&fingerprint, SMS_CLIENT_VERSION, SMS_SDK_VERSION, "");
    body.insert("mobile".into(), json!(mobile.trim()));
    body.insert("register".into(), json!("0"));
    let value: Value = http
        .post(SEND_SMS_URL)
        .header(reqwest::header::USER_AGENT, SMS_SDK_UA)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&body)
        .send()
        .await?
        .json()
        .await?;
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if token.is_empty() {
        let message = value
            .get("errorDesc")
            .or_else(|| value.get("error_description"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or("验证码发送失败");
        return Err(AppError::Api(message.to_owned()));
    }
    Ok(SmsSession {
        mobile: mobile.trim().to_owned(),
        device_id: fingerprint.device_id,
        peer_id: fingerprint.peer_id,
        device_sign: fingerprint.device_sign,
        credit_key: value.get("creditkey").and_then(Value::as_str).unwrap_or_default().to_owned(),
        token,
    })
}

/// 用短信验证码完成登录，返回账号凭据（refresh token + 设备指纹，下次直接续期）
pub async fn verify_sms(http: &reqwest::Client, session: &Value, code: &str) -> Result<Credentials> {
    #[derive(Deserialize)]
    struct SmsState {
        #[serde(default)]
        mobile: String,
        #[serde(default)]
        device_id: String,
        #[serde(default)]
        peer_id: String,
        #[serde(default)]
        device_sign: String,
        #[serde(default)]
        credit_key: String,
        #[serde(default)]
        token: String,
    }
    let state: SmsState = serde_json::from_value(session.clone())
        .map_err(|_| AppError::Invalid("短信登录会话无效，请重新发送验证码".into()))?;
    if code.trim().is_empty() || state.token.is_empty() {
        return Err(AppError::Invalid("请填写验证码，或重新发送".into()));
    }
    const SMS_CLIENT_VERSION: &str = "8.31.0.9726";
    const SMS_SDK_VERSION: &str = "231500";
    const SMS_SDK_UA: &str = "android-ok-http-client/xl-acc-sdk/version-5.0.12.512000";
    let fingerprint = DeviceFingerprint {
        device_id: state.device_id.clone(),
        peer_id: state.peer_id.clone(),
        device_sign: state.device_sign.clone(),
    };
    let mut body = sms_login_body(&fingerprint, SMS_CLIENT_VERSION, SMS_SDK_VERSION, &state.credit_key);
    body.insert("mobile".into(), json!(state.mobile));
    body.insert("smsCode".into(), json!(code.trim()));
    body.insert("token".into(), json!(state.token));
    body.insert("register".into(), json!("0"));
    let login_result: LoginResponse = http
        .post(SMS_LOGIN_URL)
        .header(reqwest::header::USER_AGENT, SMS_SDK_UA)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&body)
        .send()
        .await?
        .json()
        .await?;
    if login_result.error_code.as_deref() != Some("0") && login_result.error.as_deref() != Some("success") {
        let message = login_result
            .error_desc
            .or(login_result.error_description)
            .unwrap_or_else(|| "验证码错误或已过期".into());
        return Err(AppError::Invalid(message));
    }
    let session_id = login_result
        .session_id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Auth("验证通过但没有拿到会话 ID".into()))?;
    let (_, refresh) = exchange_session_token(http, &state.device_id, &session_id, &state.mobile).await?;
    Ok(Credentials::from([
        ("account".to_owned(), state.mobile),
        ("refreshToken".to_owned(), refresh),
        ("deviceId".to_owned(), state.device_id),
        ("peerId".to_owned(), state.peer_id),
    ]))
}

/// 网页通道签名：raw = client_id + version + host + device_id + ts → 9 层 md5(raw + salt)，前缀 "1."
fn web_captcha_sign(device_id: &str, ts_ms: i64) -> String {
    let mut h = format!("{WEB_CLIENT_ID}{WEB_CLIENT_VERSION}{WEB_SIGN_HOST}{device_id}{ts_ms}");
    for salt in WEB_CAPTCHA_SALTS {
        h = hex(&Md5::digest(format!("{h}{salt}").as_bytes()));
    }
    format!("1.{h}")
}

/// 浏览器的 deviceid 是 devicesign 字符串（wdi10.<32hex 设备id><32hex 校验>）；
/// captcha 签名链和 API 头用的是裸设备 id，传整串会被拒（invalid captcha_sign）
fn web_devicesign_device_id(value: &str) -> &str {
    if value.len() == 70 && value.starts_with("wdi10.") {
        &value[6..38]
    } else {
        value
    }
}

#[async_trait]
impl Drive for Xunlei {
    async fn quota(&self) -> Result<Quota> {
        let info: AboutData = self
            .pan(|| self.http.get(format!("{PAN_BASE}/drive/v1/about")), "GET:/drive/v1/about")
            .await?;
        Ok(Quota {
            used: quota_bytes(info.quota.as_ref().and_then(|q| q.usage.as_ref())),
            total: quota_bytes(info.quota.as_ref().and_then(|q| q.limit.as_ref())),
        })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let parent = parent_id(fid);
        Ok(self.list_dir(parent).await?.into_iter().map(to_drive_file).collect())
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let parent = parent_id(parent_fid);
        let created: FolderCreated = self
            .pan(
                || self.http.post(FILES_URL).json(&json!({
                    "kind": "drive#folder",
                    "name": name,
                    "parent_id": parent,
                    // 官方 proto 要求字符串，数字会 400
                    "space": "",
                })),
                "POST:/drive/v1/files",
            )
            .await?;
        let id = created
            .id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到新文件夹的 ID".into()))?;
        Ok(DriveFile {
            fid: id,
            name: name.to_owned(),
            is_dir: true,
            size: None,
            time: Some(now_time()),
        })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let action = format!("PATCH:/drive/v1/files/{fid}");
        self.pan::<Value>(
            || self.http
                .patch(format!("{FILES_URL}/{fid}"))
                .json(&json!({ "name": name })),
            &action,
        )
        .await?;
        Ok(())
    }

    /// 删除（进回收站）
    async fn delete(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        self.pan::<Value>(
            || self.http.post(TRASH_URL).json(&json!({ "ids": fids, "space": "" })),
            "POST:/drive/v1/files:batchTrash",
        )
        .await?;
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let action = format!("GET:/drive/v1/files/{fid}");
        let info: FileDetail = self
            .pan(
                || self.http.get(format!(
                    "{FILES_URL}/{fid}?_magic=2021&usage=PLAY&thumbnail_size=SIZE_LARGE&with=hdr10&with=subtitle_files&with=task&with=public_share_tag"
                )),
                &action,
            )
            .await?;
        let url = info
            .links
            .as_ref()
            .and_then(|links| links.get("application/octet-stream"))
            .and_then(|l| l.get("url"))
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .or(info.web_content_link.as_deref().filter(|u| !u.is_empty()))
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(url)?;
        Ok(DownloadLink {
            url: url.to_owned(),
            size: info.size,
            headers: vec![("Referer", "https://pan.xunlei.com/".to_owned())],
        })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        super::ensure_folder_by_list(self, parent_fid, name).await
    }

    /// 上传：gcid 秒传判定，未命中走 S3 V4 分片直传（不支持断点续传，中断后重传）
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        if size == 0 {
            return Err(AppError::Invalid("迅雷不支持上传空文件".into()));
        }
        self.upload_file(parent_fid, name, src, size, &ctx).await?;
        Ok(())
    }

    /// 创建分享（有效期 1/7/30 天或永久；提取码可自定义，留空服务端自动生成）
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        if fids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        let expiration = match options.expire_days {
            None => "-1".to_owned(),
            Some(days @ (1 | 7 | 30)) => days.to_string(),
            Some(_) => return Err(AppError::Invalid("迅雷分享有效期只支持 1/7/30 天或永久".into())),
        };
        let mut params = json!({
            "subscribe_push": "false",
            "WithPassCodeInLink": "true",
            "with_pass_code_in_link": "true",
        });
        if let Some(code) = options.password.as_deref().filter(|c| !c.is_empty()) {
            params["pass_code"] = json!(code);
        }
        let body = json!({
            "file_ids": fids,
            "share_to": "copy",
            "params": params,
            "title": "分享文件",
            "restore_limit": "-1",
            "expiration_days": expiration,
        });
        let data: Value = self
            .pan(|| self.http.post(SHARE_URL).json(&body), "POST:/drive/v1/share")
            .await?;
        let url = data
            .get("share_url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到分享链接".into()))?
            .to_owned();
        let password = data
            .get("pass_code")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        let expires_at = options.expire_days.map(|days| {
            (Local::now() + chrono::Duration::days(days as i64))
                .format(TIME_FORMAT)
                .to_string()
        });
        Ok(ShareLink { url, password, expires_at, warning: None })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let action = "POST:/drive/v1/files:batchMove".to_owned();
        self.pan::<Value>(
            || self.http
                .post(format!("{FILES_URL}:batchMove"))
                .json(&json!({ "ids": fids, "space": "", "parent_id": parent_id(target_fid) })),
            &action,
        )
        .await?;
        Ok(())
    }

    /// 迅雷网页接口没有提供复制
    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("迅雷复制"))
    }

    /// 回收站列表：列表接口支持 trashed 过滤
    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Ok(self.list_dir_filtered("", true).await?.into_iter().map(to_drive_file).collect())
    }

    /// 恢复回收站文件到原位置
    async fn restore(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        self.pan::<Value>(
            || self.http.post(format!("{FILES_URL}:batchUntrash")).json(&json!({ "ids": fids, "space": "" })),
            "POST:/drive/v1/files:batchUntrash",
        )
        .await?;
        Ok(())
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        self.batch_delete(fids).await
    }

    async fn empty_trash(&self) -> Result<()> {
        let ids: Vec<String> = self.list_dir_filtered("", true).await?.into_iter().map(|e| e.id).collect();
        self.batch_delete(&ids).await
    }

    /// 彻底删除（清理临时转存副本用，不进回收站）
    async fn delete_temp(&self, fids: &[String]) -> Result<()> {
        self.batch_delete(fids).await
    }

    /// 打开分享链接：返回标题和 pass_code_token 会话，root 是空串（分享根目录）
    async fn open_share(&self, share_id: &str, password: Option<&str>) -> Result<OpenedShare> {
        let url = format!(
            "{SHARE_URL}?share_id={}&pass_code={}&limit=100&page_token=&thumbnail_size=SIZE_SMALL",
            enc(share_id),
            enc(password.unwrap_or_default()),
        );
        let data: Value = self.pan(|| self.http.get(url.clone()), "GET:/drive/v1/share").await?;
        // 三种提取码状态 files 都是空数组，不识别会被误判为「分享是空的」
        match data.get("share_status").and_then(Value::as_str).unwrap_or_default() {
            "PASS_CODE_EMPTY" | "PASS_CODE_NEED" => {
                return Err(AppError::Invalid("该分享需要提取码，请填写后重试".into()));
            }
            "PASS_CODE_ERROR" => return Err(AppError::Invalid("提取码错误".into())),
            _ => {}
        }
        let session = serde_json::to_string(&json!({
            "share_id": share_id,
            "pass_code_token": data.get("pass_code_token").and_then(Value::as_str).unwrap_or_default(),
        }))?;
        Ok(OpenedShare {
            title: data
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or("迅雷分享")
                .to_owned(),
            session,
            root: String::new(),
        })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        let mut files = Vec::new();
        let mut token = String::new();
        for page in 1usize.. {
            super::check_page(page)?;
            let url = format!(
                "{SHARE_DETAIL_URL}?share_id={}&parent_id={}&pass_code_token={}&limit=100&page_token={}&thumbnail_size=SIZE_SMALL",
                enc(&s.share_id),
                enc(dir),
                enc(&s.pass_code_token),
                enc(&token),
            );
            let page: Value = self
                .pan(|| self.http.get(url.clone()), "GET:/drive/v1/share/detail")
                .await?;
            // 逐条解析：某个字段类型变了只跳过那一条，不能让整页显示成空文件夹
            let raw = page.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
            for value in raw {
                match serde_json::from_value::<Entry>(value) {
                    Ok(entry) => files.push(to_drive_file(entry)),
                    Err(e) => eprintln!("[allpan] 迅雷分享列表有一项解析失败，已跳过：{e}"),
                }
            }
            token = page
                .get("next_page_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if token.is_empty() {
                break;
            }
        }
        Ok(files)
    }

    /// 转存分享文件到自己的网盘
    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        let target = parent_id(target_fid);
        self.restore_share(&s.share_id, &s.pass_code_token, target, fids).await?;
        Ok(())
    }

    /// 我创建的分享。已按网页版抓包校准（2026-11-29）：
    /// GET /drive/v1/share/list?space=&limit=100&withCaptcha=true&withCredentials=true
    async fn list_my_shares(&self) -> Result<Vec<ShareRecord>> {
        let mut records = Vec::new();
        let mut token = String::new();
        loop {
            super::check_page(records.len() / 100 + 1)?;
            let url = format!(
                "{PAN_BASE}/drive/v1/share/list?space=&limit=100&withCaptcha=true&withCredentials=true&page_token={token}"
            );
            let value = self.pan::<Value>(|| self.http.get(url.clone()), "GET:/drive/v1/share/list").await?;
            let empty = Vec::new();
            let list = ["shares", "list", "share_list", "records"]
                .iter()
                .find_map(|k| value.get(*k).and_then(Value::as_array))
                .unwrap_or(&empty);
            records.extend(list.iter().filter_map(parse_xunlei_share));
            token = value
                .get("next_page_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if token.is_empty() || list.is_empty() {
                break;
            }
        }
        Ok(records)
    }

    /// 取消分享。已按网页版抓包校准：POST /drive/v1/share/delete，
    /// body {"space":"","share_id":…}，一次一条（批量由上层逐个调用）
    async fn cancel_shares(&self, share_ids: &[String]) -> Result<()> {
        for share_id in share_ids {
            let body = json!({ "space": "", "share_id": share_id });
            let url = format!("{PAN_BASE}/drive/v1/share/delete");
            let _: Value = self
                .pan::<Value>(
                    || self.http.post(&url).json(&body),
                    "POST:/drive/v1/share/delete",
                )
                .await?;
        }
        Ok(())
    }

    /// 分享文件下载：转存一份到临时目录拿直链，结束后由传输队列删除副本
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let temp = self.ensure_temp_dir().await?;
        // 先记下临时目录里已有的文件：拿不到新旧 id 映射时，多出来的那个就是这次的副本
        let before: std::collections::HashSet<String> = self.list_dir(&temp).await?.into_iter().map(|e| e.id).collect();
        let copy = fid.to_owned();
        let new_ids = self.restore_share(&s.share_id, &s.pass_code_token, &temp, &[copy]).await?;
        let new_id = match new_ids.into_iter().find(|id| !id.is_empty()) {
            Some(id) => id,
            None => {
                let added: Vec<String> = self
                    .list_dir(&temp)
                    .await?
                    .into_iter()
                    .map(|e| e.id)
                    .filter(|id| !before.contains(id))
                    .collect();
                match <[String; 1]>::try_from(added) {
                    Ok([id]) => id,
                    // 找不到或多出好几个（别的下载同时在转存）就分不清是哪个，宁可报错也不乱删
                    Err(_) => return Err(AppError::Api("转存成功但没有拿到文件副本，请稍后重试".into())),
                }
            }
        };
        let link = self.download_link(&new_id).await?;
        Ok(ShareDownload { link, cleanup: Some(new_id) })
    }
}

#[derive(Deserialize)]
struct LoginResponse {
    #[serde(default, rename = "errorCode")]
    error_code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, rename = "errorDesc")]
    error_desc: Option<String>,
    #[serde(default, rename = "error_description")]
    error_description: Option<String>,
    #[serde(default, rename = "verifyType")]
    verify_type: Option<String>,
    #[serde(default, rename = "sessionID")]
    session_id: Option<String>,
    #[serde(default, rename = "userID")]
    user_id: Option<String>,
}

impl LoginResponse {
    /// 触发验证面板 / 短信验证：review_panel、1007、verifyType 非空
    fn need_sms(&self) -> bool {
        self.error.as_deref() == Some("review_panel")
            || self.error_code.as_deref() == Some("1007")
            || self.verify_type.as_deref().is_some_and(|v| !v.is_empty())
    }
}

#[derive(Deserialize, Default)]
struct TokenResponse {
    #[serde(default, rename = "access_token")]
    access_token: Option<String>,
    #[serde(default, rename = "accessToken")]
    access_token_alt: Option<String>,
    #[serde(default, rename = "refresh_token")]
    refresh_token: Option<String>,
    /// 用户 ID，验证码 meta 的 user_id 要用它
    #[serde(default)]
    sub: Option<String>,
    #[serde(default, rename = "user_id")]
    user_id: Option<String>,
}

/// 从 access_token（JWT）的 payload 里取 sub，TokenResponse 没给用户 ID 时兜底
fn jwt_sub(token: &str) -> Option<String> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get("sub").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

#[derive(Deserialize)]
struct ListData {
    #[serde(default)]
    files: Vec<Entry>,
    #[serde(default, rename = "next_page_token")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default, rename = "id")]
    id: String,
    #[serde(default, rename = "name")]
    name: String,
    /// 接口把字节数当字符串返回（"0"、"1024"），也兼容数字
    #[serde(default, rename = "size", deserialize_with = "de_u64")]
    size: u64,
    #[serde(default, rename = "kind")]
    kind: Option<String>,
    #[serde(default, rename = "modified_time")]
    modified_time: Option<String>,
}

fn to_drive_file(entry: Entry) -> DriveFile {
    let is_dir = entry.kind.as_deref() == Some("drive#folder");
    DriveFile {
        fid: entry.id,
        name: entry.name,
        is_dir,
        size: (!is_dir).then_some(entry.size),
        // 接口给的是 RFC 3339，前端要 "YYYY-MM-DD HH:mm"
        time: entry.modified_time.as_deref().and_then(super::format_time),
    }
}

/// open_share 返回的会话（前端原样传回）
#[derive(Deserialize)]
struct ShareSession {
    share_id: String,
    #[serde(default)]
    pass_code_token: String,
}

#[derive(Deserialize)]
struct FolderCreated {
    #[serde(default)]
    id: Option<String>,
}

/// 迅雷的根目录 parent_id 是空串，传 "0" 会报"文件(夹)不存在"；
/// 前端约定的根 fid 是 "0"（已保存的账号也是），在这里统一换掉
fn parent_id(fid: &str) -> &str {
    if fid == "0" { "" } else { fid }
}

/// 分享条目防御式解析：字段名逐字段回退，解析不出的条目跳过
fn parse_xunlei_share(entry: &Value) -> Option<ShareRecord> {
    let share_id = ["shareID", "shareId", "id"]
        .iter()
        .find_map(|k| match entry.get(*k) {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        })?;
    let title = ["shareTitle", "title", "name", "shareName"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .unwrap_or_default();
    let created = ["createdTime", "createTime", "createdAt"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .map(str::to_owned);
    let password = ["passCode", "passcode", "pwd"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(ShareRecord { share_id, title: title.to_owned(), url: String::new(), created, expire_days: None, password })
}

#[derive(Deserialize)]
struct AboutData {
    quota: Option<QuotaField>,
}

#[derive(Deserialize)]
struct QuotaField {
    /// 接口把字节数当字符串返回（"10737418240"），也兼容数字
    #[serde(default, rename = "usage")]
    usage: Option<Value>,
    #[serde(default, rename = "limit")]
    limit: Option<Value>,
}

fn quota_bytes(value: Option<&Value>) -> u64 {
    number(value).unwrap_or(0)
}

/// 迅雷的数字字段常常是字符串，两种都接受；空串、null 和解析不了的当作没有
fn number(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn de_u64<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    Ok(number(Some(&Value::deserialize(d)?)).unwrap_or(0))
}

fn de_opt_u64<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<u64>, D::Error> {
    Ok(number(Some(&Value::deserialize(d)?)))
}

#[derive(Deserialize)]
struct FileDetail {
    #[serde(default)]
    links: Option<Value>,
    #[serde(default, rename = "web_content_link")]
    web_content_link: Option<String>,
    #[serde(default, rename = "size", deserialize_with = "de_opt_u64")]
    size: Option<u64>,
}
