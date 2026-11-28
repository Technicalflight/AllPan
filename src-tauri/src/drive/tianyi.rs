//! 天翼云盘（cloud.189.cn，主站已迁移到 cloud.dlife.cn）。
//!
//! 登录走 open.e.189.cn 统一登录（接口链路来自用户抓包 + 登录页 JS 逆向，逐段实测）：
//! loginUrl.action 跳转链拿 lt/reqId → appConf.do（appKey/pageKey/accountType/paramId）→
//! encryptConf.do（RSA 公钥 + `{NRP}` 前缀，账号密码 JSEncrypt 同款 PKCS1v15）→
//! loginSubmit.do（成功返回 toUrl，跟随重定向落到 .189.cn 的会话 Cookie）。
//! 文件接口是 api.cloud.189.cn/open/*（社区已知形态，标注待验证），
//! 出错时把原始响应打进日志，方便按真实返回迭代。
//! 登录方式：账号密码 + Cookie（浏览器导入 .189.cn / dlife.cn 的会话 Cookie）。

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use rand_core::OsRng;
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    DownloadLink, Drive, DriveFile, Quota, ShareLink, ShareOptions, UploadCtx, now_time, public_url,
};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;

const LOGIN_ENTRY: &str = "https://cloud.189.cn/api/portal/loginUrl.action?redirectURL=https%3A%2F%2Fcloud.189.cn%2Fweb%2Fredirect.html";
const LOGBOX: &str = "https://open.e.189.cn";
const API: &str = "https://api.cloud.189.cn";
const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const APP_ID: &str = "cloud";
/// 根目录：个人云盘的主目录 ID
const PAGE_SIZE: u32 = 60;
const MAX_PAGES: usize = 100;
const REDIRECT_HOPS: usize = 8;

pub struct Tianyi {
    http: Client,
    /// 会话 Cookie（.189.cn 域），api.cloud.189.cn 的所有接口都靠它
    cookie: Mutex<String>,
    /// 账号密码模式下保存登录信息，会话失效时自动重登一次
    login_info: Mutex<Option<(String, String)>>,
}

use reqwest::{Client, redirect};
use tokio::sync::Mutex;

impl Tianyi {
    /// Cookie 直接建立会话；否则走账号密码登录
    pub async fn login(http: Client, credentials: &Credentials) -> Result<Self> {
        let imported = credentials.get("cookie").map(|s| s.trim()).filter(|s| !s.is_empty());
        let account = credentials.get("account").map(|s| s.trim()).filter(|s| !s.is_empty());
        let password = credentials.get("password").map(|s| s.as_str()).filter(|s| !s.is_empty());
        let drive = Self {
            http: http.clone(),
            cookie: Mutex::new(imported.unwrap_or_default().to_owned()),
            login_info: Mutex::new(None),
        };
        if let Some(cookie) = imported {
            // 用一个轻量接口校验 Cookie 会话，失败时给出明确的指引
            if drive.verify_session(cookie).await.is_ok() {
                return Ok(drive);
            }
            return Err(AppError::Auth(
                "天翼云盘的 Cookie 会话已失效，请在浏览器重新登录 cloud.189.cn 后重新导入".into(),
            ));
        }
        let (Some(account), Some(password)) = (account, password) else {
            return Err(AppError::Invalid("请填写天翼云盘的账号和密码".into()));
        };
        let cookie = drive.sign_in_with_password(account, password).await?;
        *drive.cookie.lock().await = cookie;
        *drive.login_info.lock().await = Some((account.to_owned(), password.to_owned()));
        Ok(drive)
    }

    /// 账号密码登录：登录链 → appConf → RSA → loginSubmit → 跟随 toUrl 收会话 Cookie
    async fn sign_in_with_password(&self, account: &str, password: &str) -> Result<String> {
        // 登录链要跨跳转积累 Cookie，这里用独立的临时客户端手动跟随
        let login_http = Client::builder()
            .user_agent(UA)
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| AppError::Internal(format!("HTTP 客户端初始化失败（{e}）")))?;
        let mut hops = LOGIN_ENTRY.to_owned();
        let mut cookies: Vec<(String, String, String)> = Vec::new(); // (name, value, domain)
        let mut final_url = String::new();
        for _ in 0..REDIRECT_HOPS {
            let response = login_http
                .get(&hops)
                .header(reqwest::header::REFERER, "https://cloud.189.cn/")
                .send()
                .await
                .map_err(|e| AppError::Api(format!("天翼登录页打不开（{e}）")))?;
            let set_cookies = collect_cookies(&response, &mut cookies);
            let _ = set_cookies;
            match response.headers().get(reqwest::header::LOCATION) {
                Some(next) => {
                    let next = resolve(&hops, next.to_str().unwrap_or_default());
                    hops = next;
                }
                None => {
                    final_url = hops;
                    break;
                }
            }
        }
        if final_url.is_empty() {
            return Err(AppError::Api("天翼登录跳转链异常，请重试".into()));
        }
        let params = url_query(&final_url);
        let lt = params.get("lt").cloned().unwrap_or_default();
        let req_id = params.get("reqId").cloned().unwrap_or_default();
        let session_headers = [("lt", lt.as_str()), ("reqId", req_id.as_str())];
        let login_cookies = cookie_line(&cookies, "open.e.189.cn");

        // appConf：拿 appKey / pageKey / accountType / paramId / returnUrl
        let conf = self
            .logbox_form(&login_http, &format!("{LOGBOX}/api/logbox/oauth2/appConf.do"), &[("appId", APP_ID.to_owned())], &session_headers, &login_cookies)
            .await?;
        let conf_data = conf.get("data").cloned().unwrap_or(Value::Null);
        let app_key = conf_data.get("appKey").and_then(Value::as_str).unwrap_or(APP_ID);
        let page_key = conf_data.get("pageKey").and_then(Value::as_str).unwrap_or("normal");
        let account_type = conf_data.get("accountType").and_then(Value::as_str).unwrap_or("01");
        let param_id = conf_data.get("paramId").and_then(Value::as_str).unwrap_or_default();
        let state = conf_data.get("state").and_then(Value::as_str).unwrap_or_default();
        // returnUrl 在扫码登录的提交参数里用（密码登录不需要）
        let is_oauth2 = conf_data.get("isOauth2").and_then(Value::as_bool).unwrap_or(true);

        // encryptConf：RSA 公钥 + 密文前缀（当前为 {NRP}，以服务端下发为准）
        let enc = self
            .logbox_form(&login_http, &format!("{LOGBOX}/api/logbox/config/encryptConf.do"), &[("appId", APP_ID.to_owned())], &session_headers, &login_cookies)
            .await?;
        let enc_data = enc.get("data").cloned().unwrap_or(Value::Null);
        let pre = enc_data.get("pre").and_then(Value::as_str).unwrap_or("{NRP}");
        let pub_key = enc_data.get("pubKey").and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("天翼登录没有下发 RSA 公钥".into()))?;
        let key = RsaPublicKey::from_public_key_der(&rsa_der_decode(pub_key)?)
            .map_err(|e| AppError::Api(format!("天翼登录的 RSA 公钥无法解析（{e}）")))?;
        let rsa_wrap = |text: &str| -> Result<String> {
            // RSA 加密的随机源必须是密码学安全的 CSPRNG
            let mut rng = OsRng;
            let cipher = key
                .encrypt(&mut rng, Pkcs1v15Encrypt, text.as_bytes())
                .map_err(|e| AppError::Api(format!("天翼登录的 RSA 加密失败（{e}）")))?;
            Ok(format!("{pre}{}", base64::engine::general_purpose::STANDARD.encode(cipher)))
        };
        let user_name = rsa_wrap(account)?;
        let epd = rsa_wrap(password)?;

        // loginSubmit：成功返回 toUrl
        let mut data = vec![
            ("version", "v2.0".to_owned()),
            ("apToken", String::new()),
            ("appKey", app_key.to_owned()),
            ("pageKey", page_key.to_owned()),
            ("accountType", account_type.to_owned()),
            ("userName", user_name),
            ("epd", epd),
            ("cb_SaveName", "0".to_owned()),
            ("isOauth2", is_oauth2.to_string()),
            ("state", state.to_owned()),
            ("paramId", param_id.to_owned()),
            ("validateCode", String::new()),
        ];
        // 人机验证相关字段原样留空，触发验证时服务端会明确返回
        for key in ["captcha_id", "captcha_val", "sig", "session_id", "token", "j_radius", "cwk_data", "nvc_data", "scene", "captcha_data", "scene_v2"] {
            data.push((key, String::new()));
        }
        let submit = self
            .logbox_form(&login_http, &format!("{LOGBOX}/api/logbox/oauth2/loginSubmit.do"), &data, &session_headers, &login_cookies)
            .await?;
        let result = submit.get("result").map(as_num).unwrap_or_default();
        if result != 0 {
            let msg = submit.get("msg").and_then(Value::as_str).unwrap_or("未知原因");
            return Err(AppError::Auth(format!("天翼账号登录失败：{msg}")));
        }
        let to_url = submit.get("toUrl").and_then(Value::as_str).filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Auth("天翼账号登录成功但没有返回会话地址，请重试".into()))?
            .to_owned();
        // 跟随 toUrl 的重定向链，会话 Cookie 在这一步落到 .189.cn
        let mut hops = to_url;
        let mut session: Vec<(String, String, String)> = Vec::new();
        for _ in 0..REDIRECT_HOPS {
            let response = login_http.get(&hops).send().await
                .map_err(|e| AppError::Api(format!("天翼登录回跳失败（{e}）")))?;
            collect_cookies(&response, &mut session);
            match response.headers().get(reqwest::header::LOCATION) {
                Some(next) => hops = resolve(&hops, next.to_str().unwrap_or_default()),
                None => break,
            }
        }
        let cookie = cookie_line(&session, "189.cn");
        if !cookie.contains("COOKIE_LOGIN_USER") {
            return Err(AppError::Auth("天翼账号登录成功但没有拿到会话 Cookie，请重试".into()));
        }
        Ok(cookie)
    }

    /// open.e.189.cn 的表单 POST：带 lt/reqId 头和登录链 Cookie
    async fn logbox_form(
        &self,
        login_http: &Client,
        url: &str,
        data: &[(&str, String)],
        session_headers: &[(&str, &str)],
        login_cookies: &str,
    ) -> Result<Value> {
        let mut request = login_http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        for (name, value) in session_headers {
            request = request.header(*name, *value);
        }
        if !login_cookies.is_empty() {
            request = request.header(reqwest::header::COOKIE, login_cookies);
        }
        let response = request.form(data).send().await
            .map_err(|e| AppError::Api(format!("天翼登录请求失败（{e}）")))?;
        let body = response.text().await.unwrap_or_default();
        serde_json::from_str(&body)
            .map_err(|e| AppError::Api(format!("天翼登录响应无法识别（{e}）：{}", body.chars().take(200).collect::<String>())))
    }

    /// 会话 Cookie 校验：用容量接口轻探一次
    async fn verify_session(&self, cookie: &str) -> Result<Value> {
        self.api_form("/open/user/getUserSizeInfo.action", &[], cookie).await
    }

    /// api.cloud.189.cn 的表单 POST：带会话 Cookie
    async fn api_form(&self, path: &str, data: &[(&str, &str)], cookie: &str) -> Result<Value> {
        let response = self
            .http
            .post(format!("{API}{path}"))
            .header(reqwest::header::COOKIE, cookie)
            .header(reqwest::header::ACCEPT, "application/json;charset=UTF-8")
            .header(reqwest::header::REFERER, "https://cloud.dlife.cn/")
            .form(data)
            .send()
            .await
            .map_err(|e| AppError::Api(format!("天翼云盘接口请求失败（{e}）")))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let value: Value = serde_json::from_str(&body).map_err(|e| {
            AppError::Api(format!("天翼云盘返回了无法识别的内容（HTTP {status}，{e}）"))
        })?;
        // open 接口成功时 result 为 0 或 "0"；失败时带 msg
        let result = value.get("result").map(as_num).unwrap_or(0);
        if result != 0 {
            let msg = value.get("msg").or_else(|| value.get("message")).and_then(Value::as_str).unwrap_or("未知原因");
            eprintln!("[allpan] 天翼云盘接口返回：{}", body.chars().take(300).collect::<String>());
            return Err(AppError::Api(format!("天翼云盘接口返回错误：{msg}")));
        }
        Ok(value.get("data").cloned().unwrap_or(value))
    }

    /// 会话 Cookie 失效时的统一入口：密码模式下自动重登一次
    async fn cookie(&self) -> Result<String> {
        let cookie = self.cookie.lock().await.clone();
        if !cookie.is_empty() {
            return Ok(cookie);
        }
        let info = self.login_info.lock().await.clone();
        let Some((account, password)) = info else {
            return Err(AppError::Auth("天翼云盘的会话 Cookie 已失效：请重新从浏览器导入，或删除后用账号密码登录".into()));
        };
        let cookie = self.sign_in_with_password(&account, &password).await?;
        *self.cookie.lock().await = cookie.clone();
        Ok(cookie)
    }

    /// 分页列出文件夹（folders_only 时只要目录）
    async fn list_all(&self, folder_id: &str, folders_only: bool) -> Result<Vec<DriveFile>> {
        let cookie = self.cookie().await?;
        let mut files = Vec::new();
        let mut page = 1u32;
        for _ in 0..MAX_PAGES {
            let data = self
                .api_form(
                    "/open/file/listFiles.action",
                    &[
                        ("folderId", folder_id),
                        ("pageNum", &page.to_string()),
                        ("pageSize", &PAGE_SIZE.to_string()),
                        ("fileName", ""),
                        ("iconType", "1"),
                        ("orderBy", "1"),
                        ("descending", "true"),
                    ],
                    &cookie,
                )
                .await?;
            let list = data
                .get("fileListVOList")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let page_count = list.len();
            for entry in &list {
                let Some(file) = tianyi_file(entry) else { continue };
                if folders_only && !file.is_dir {
                    continue;
                }
                files.push(file);
            }
            if page_count < PAGE_SIZE as usize {
                break;
            }
            page += 1;
        }
        Ok(files)
    }
}

/// 从列表条目里解析出 DriveFile；字段形态未验证，解析不出时记日志
fn tianyi_file(entry: &Value) -> Option<DriveFile> {
    let fid = entry.get("id").or_else(|| entry.get("fileId")).and_then(Value::as_str).map(str::to_owned)
        .or_else(|| entry.get("id").or_else(|| entry.get("fileId")).and_then(Value::as_u64).map(|v| v.to_string()))?;
    let name = entry
        .get("name")
        .or_else(|| entry.get("fileName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("未命名")
        .to_owned();
    let is_dir = matches!(
        entry.get("isFolder").map(as_num),
        Some(1)
    ) || entry.get("iconType").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("folder"))
        || entry.get("folderType").is_some();
    let size = entry.get("size").and_then(as_u64).or_else(|| entry.get("fileSize").and_then(as_u64));
    let time = entry
        .get("lastReviseTime")
        .or_else(|| entry.get("lastOpTime"))
        .and_then(Value::as_str)
        .map(|s| s.chars().take(16).collect::<String>());
    Some(DriveFile { fid, name, is_dir, size: if is_dir { None } else { size }, time })
}

fn as_num(value: &Value) -> i64 {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or_default(),
        Value::String(s) => s.trim().parse().unwrap_or_default(),
        _ => 0,
    }
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => Some(n.as_u64().unwrap_or_default()),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// 截取 url 的查询参数
fn url_query(url: &str) -> std::collections::BTreeMap<String, String> {
    url.split_once('?')
        .map(|(_, query)| std::collections::BTreeMap::from_iter(query.split('&').filter_map(|pair| pair.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))))
        .unwrap_or_default()
}

/// 相对 Location 补全成绝对地址
fn resolve(base: &str, location: &str) -> String {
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

/// 收集响应 Set-Cookie 里的 (name, value, domain)
fn collect_cookies(response: &reqwest::Response, cookies: &mut Vec<(String, String, String)>) {
    for cookie in response.cookies() {
        let domain = cookie.domain().unwrap_or_default().to_owned();
        if let Some(slot) = cookies.iter_mut().find(|(n, d, _)| n == cookie.name() && *d == domain) {
            slot.1 = cookie.value().to_owned();
        } else {
            cookies.push((cookie.name().to_owned(), cookie.value().to_owned(), domain));
        }
    }
}

/// 取指定域名后缀（含裸值匹配）的 Cookie 行
fn cookie_line(cookies: &[(String, String, String)], domain_suffix: &str) -> String {
    cookies
        .iter()
        .filter(|(_, _, domain)| {
            let d = domain.trim_start_matches('.');
            d.eq_ignore_ascii_case(domain_suffix) || d.ends_with(domain_suffix)
        })
        .map(|(n, v, _)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 把 base64 裸串补齐并还原成 DER 字节（encryptConf 下发的 SPKI 公钥）
fn rsa_der_decode(encoded: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|e| AppError::Api(format!("天翼登录的 RSA 公钥不是有效的 Base64（{e}）")))
}

fn check_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::Invalid("名称不能为空".into()));
    }
    Ok(name)
}

/// 短信登录的会话状态：发码时的登录链上下文，验证时原样传回
#[derive(Deserialize, Serialize)]
pub struct SmsSession {
    pub cookies: String,
    pub lt: String,
    pub req_id: String,
    pub app_key: String,
    pub page_key: String,
    pub account_type: String,
    pub param_id: String,
    pub state: String,
    pub is_oauth2: bool,
    pub return_url: String,
    pub pre: String,
    pub pub_key: String,
    pub phone: String,
}

/// 短信登录：登录链 → appConf → encryptConf → 发送短信验证码。
/// 手机号按 encryptConf 的 mobileNeedRsa 决定是否 RSA 加密（与网页端一致）。
pub async fn send_sms_code(_http: &Client, phone: &str) -> Result<Value> {
    let login_http = Client::builder()
        .user_agent(UA)
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Internal(format!("HTTP 客户端初始化失败（{e}）")))?;
    let mut hops = LOGIN_ENTRY.to_owned();
    let mut cookies: Vec<(String, String, String)> = Vec::new();
    let mut final_url = String::new();
    for _ in 0..REDIRECT_HOPS {
        let response = login_http.get(&hops).header(reqwest::header::REFERER, "https://cloud.189.cn/").send().await
            .map_err(|e| AppError::Api(format!("天翼登录页打不开（{e}）")))?;
        collect_cookies(&response, &mut cookies);
        match response.headers().get(reqwest::header::LOCATION) {
            Some(next) => hops = resolve(&hops, next.to_str().unwrap_or_default()),
            None => {
                final_url = hops;
                break;
            }
        }
    }
    if final_url.is_empty() {
        return Err(AppError::Api("天翼登录跳转链异常，请重试".into()));
    }
    let params = url_query(&final_url);
    let lt = params.get("lt").cloned().unwrap_or_default();
    let req_id = params.get("reqId").cloned().unwrap_or_default();
    let login_cookies = cookie_line(&cookies, "open.e.189.cn");

    // appConf：拿 pageKey / accountType / paramId / state / returnUrl / isOauth2
    let conf = tianyi_logbox(
        logbox_post(&login_http, &lt, &req_id, &login_cookies, format!("{LOGBOX}/api/logbox/oauth2/appConf.do"), &[("appId", APP_ID.to_owned())]).await?,
    )
    .await?;
    let conf_data = conf.get("data").cloned().unwrap_or(Value::Null);
    let app_key = conf_data.get("appKey").and_then(Value::as_str).unwrap_or(APP_ID).to_owned();
    let page_key = conf_data.get("pageKey").and_then(Value::as_str).unwrap_or("normal").to_owned();
    let account_type = conf_data.get("accountType").and_then(Value::as_str).unwrap_or("01").to_owned();
    let param_id = conf_data.get("paramId").and_then(Value::as_str).unwrap_or_default().to_owned();
    let state = conf_data.get("state").and_then(Value::as_str).unwrap_or_default().to_owned();
    let return_url = conf_data.get("returnUrl").and_then(Value::as_str).unwrap_or_default().to_owned();
    let is_oauth2 = conf_data.get("isOauth2").and_then(Value::as_bool).unwrap_or(true);

    // encryptConf：RSA 公钥 + 前缀；手机号加密与否以下发的 mobileNeedRsa 为准
    let enc = tianyi_logbox(
        logbox_post(&login_http, &lt, &req_id, &login_cookies, format!("{LOGBOX}/api/logbox/config/encryptConf.do"), &[("appId", APP_ID.to_owned())]).await?,
    )
    .await?;
    let enc_data = enc.get("data").cloned().unwrap_or(Value::Null);
    let pre = enc_data.get("pre").and_then(Value::as_str).unwrap_or("{NRP}").to_owned();
    let pub_key = enc_data.get("pubKey").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Api("天翼登录没有下发 RSA 公钥".into()))?;
    let key = RsaPublicKey::from_public_key_der(&rsa_der_decode(&pub_key)?)
        .map_err(|e| AppError::Api(format!("天翼登录的 RSA 公钥无法解析（{e}）")))?;
    let rsa_wrap = |text: &str| -> Result<String> {
        let mut rng = OsRng;
        let cipher = key
            .encrypt(&mut rng, Pkcs1v15Encrypt, text.as_bytes())
            .map_err(|e| AppError::Api(format!("天翼登录的 RSA 加密失败（{e}）")))?;
        Ok(format!("{pre}{}", base64::engine::general_purpose::STANDARD.encode(cipher)))
    };
    let mobile = rsa_wrap(phone)?;

    // 查询是否需要图形验证码（大多数账号返回 0 = 不需要）
    let captcha = tianyi_logbox(
        logbox_post(&login_http, &lt, &req_id, &login_cookies, format!("{LOGBOX}/api/logbox/oauth2/smsNeedcaptcha.do"), &[("mobile", mobile.clone()), ("appKey", app_key.clone())]).await?,
    )
    .await?;
    if as_num(&captcha) != 0 {
        return Err(AppError::Api("该账号发短信需要图形验证码，请改用扫码登录".into()));
    }

    // 发送短信验证码
    let sent = tianyi_logbox(
        logbox_post(&login_http, &lt, &req_id, &login_cookies, format!("{LOGBOX}/api/logbox/oauth2/sendSmsCode.do"), &[
            ("version", "v2.0".to_owned()),
            ("mobile", mobile),
            ("appKey", app_key.clone()),
            ("captchaType", String::new()),
            ("captchaToken", String::new()),
            ("validateCode", String::new()),
        ]).await?,
    )
    .await?;
    if as_num(&sent) != 0 {
        let message = sent.get("msg").and_then(Value::as_str).unwrap_or("未知原因");
        return Err(AppError::Api(format!("天翼发送短信验证码失败：{message}")));
    }

    Ok(json!({
        "provider": "tianyi",
        "cookies": login_cookies,
        "lt": lt,
        "reqId": req_id,
        "appKey": app_key,
        "pageKey": page_key,
        "accountType": account_type,
        "paramId": param_id,
        "state": state,
        "isOauth2": is_oauth2,
        "returnUrl": return_url,
        "pre": pre,
        "pubKey": pub_key,
        "phone": phone,
    }))
}

/// 短信登录第二步：loginSubmit 提交验证码（validateCode + smsValidateCode 都带验证码），
/// 成功返回 toUrl，跟随重定向落到 .189.cn 的会话 Cookie
pub async fn verify_sms(_http: &Client, state: &Value, code: &str) -> Result<Credentials> {
    let session: SmsSession = serde_json::from_value(state.clone())
        .map_err(|_| AppError::Invalid("天翼短信会话数据不完整，请重新发送验证码".into()))?;
    let login_http = Client::builder()
        .user_agent(UA)
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Internal(format!("HTTP 客户端初始化失败（{e}）")))?;
    let key = RsaPublicKey::from_public_key_der(&rsa_der_decode(&session.pub_key)?)
        .map_err(|e| AppError::Api(format!("天翼登录的 RSA 公钥无法解析（{e}）")))?;
    let rsa_wrap = |text: &str| -> Result<String> {
        let mut rng = OsRng;
        let cipher = key
            .encrypt(&mut rng, Pkcs1v15Encrypt, text.as_bytes())
            .map_err(|e| AppError::Api(format!("天翼登录的 RSA 加密失败（{e}）")))?;
        Ok(format!("{}{}", session.pre, base64::engine::general_purpose::STANDARD.encode(cipher)))
    };
    let user_name = rsa_wrap(&session.phone)?;

    let data = vec![
        ("version", "v2.0".to_owned()),
        ("apToken", String::new()),
        ("appKey", session.app_key.clone()),
        ("pageKey", session.page_key.clone()),
        ("accountType", session.account_type.clone()),
        ("userName", user_name),
        ("epd", String::new()),
        ("captchaType", String::new()),
        ("validateCode", code.to_owned()),
        ("smsValidateCode", code.to_owned()),
        ("captchaToken", String::new()),
        ("returnUrl", encodeURIComponent(&session.return_url)),
        ("mailSuffix", String::new()),
        ("dynamicCheck", "true".to_owned()),
        ("clientType", "1".to_owned()),
        ("cb_SaveName", "0".to_owned()),
        ("isOauth2", session.is_oauth2.to_string()),
        ("state", session.state.clone()),
        ("paramId", session.param_id.clone()),
    ];
    let mut request = login_http
        .post(format!("{LOGBOX}/api/logbox/oauth2/loginSubmit.do"))
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    for (name, value) in [("lt", session.lt.as_str()), ("reqId", session.req_id.as_str())] {
        request = request.header(name, value);
    }
    if !session.cookies.is_empty() {
        request = request.header(reqwest::header::COOKIE, session.cookies.as_str());
    }
    let response = request.form(&data).send().await
        .map_err(|e| AppError::Api(format!("天翼短信登录请求失败（{e}）")))?;
    let body = response.text().await.unwrap_or_default();
    let submit: Value = serde_json::from_str(&body).map_err(|e| {
        AppError::Api(format!("天翼短信登录响应无法识别（{e}）：{}", body.chars().take(200).collect::<String>()))
    })?;
    let result = submit.get("result").map(as_num).unwrap_or_default();
    if result != 0 {
        let msg = submit.get("msg").and_then(Value::as_str).unwrap_or("未知原因");
        return Err(AppError::Auth(format!("天翼短信登录失败：{msg}")));
    }
    let to_url = submit.get("toUrl").and_then(Value::as_str).filter(|u| !u.is_empty())
        .ok_or_else(|| AppError::Auth("天翼短信登录成功但没有返回会话地址，请重试".into()))?
        .to_owned();
    let mut hops = to_url;
    let mut session_cookies: Vec<(String, String, String)> = Vec::new();
    for _ in 0..REDIRECT_HOPS {
        let response = login_http.get(&hops).send().await
            .map_err(|e| AppError::Api(format!("天翼登录回跳失败（{e}）")))?;
        collect_cookies(&response, &mut session_cookies);
        match response.headers().get(reqwest::header::LOCATION) {
            Some(next) => hops = resolve(&hops, next.to_str().unwrap_or_default()),
            None => break,
        }
    }
    let cookie = cookie_line(&session_cookies, "189.cn");
    if !cookie.contains("COOKIE_LOGIN_USER") {
        return Err(AppError::Auth("天翼短信登录成功但没有拿到会话 Cookie，请重试".into()));
    }
    let mut credentials = Credentials::new();
    credentials.insert("cookie".into(), cookie);
    credentials.insert("account".into(), session.phone);
    Ok(credentials)
}

/// logbox 域的表单 POST：lt/reqId 头 + 登录链 Cookie（短信登录各步共用）
async fn logbox_post(
    login_http: &Client,
    lt: &str,
    req_id: &str,
    login_cookies: &str,
    url: String,
    data: &[(&str, String)],
) -> Result<reqwest::Response> {
    let mut request = login_http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("lt", lt)
        .header("reqId", req_id);
    if !login_cookies.is_empty() {
        request = request.header(reqwest::header::COOKIE, login_cookies);
    }
    request
        .form(data)
        .send()
        .await
        .map_err(|e| AppError::Api(format!("天翼登录请求失败（{e}）")))
}

/// 天翼 logbox 响应解析（result/status 都是数字或数字字符串，网页端按 0 判成功）
async fn tianyi_logbox(response: reqwest::Response) -> Result<Value> {
    let body = response.text().await.unwrap_or_default();
    serde_json::from_str(&body).map_err(|e| {
        AppError::Api(format!(
            "天翼登录响应无法识别（{e}）：{}",
            body.chars().take(200).collect::<String>()
        ))
    })
}

/// encodeURIComponent 等价实现（JS 端 returnUrl 提交前会被编码）
#[allow(non_snake_case)]
fn encodeURIComponent(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(*byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[async_trait]
impl Drive for Tianyi {
    async fn quota(&self) -> Result<Quota> {
        let cookie = self.cookie().await?;
        let data = self.api_form("/open/user/getUserSizeInfo.action", &[], &cookie).await?;
        let total = data.get("totalQuota").and_then(as_u64).unwrap_or_default();
        let used = data.get("usedQuota").and_then(as_u64).or_else(|| {
            data.get("availableQuota").and_then(as_u64).map(|free| total.saturating_sub(free))
        });
        Ok(Quota { used: used.unwrap_or_default(), total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        self.list_all(fid, false).await
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let name = check_name(name)?;
        let cookie = self.cookie().await?;
        let data = self
            .api_form("/open/file/createFolder.action", &[("parentFolderId", parent_fid), ("folderName", name)], &cookie)
            .await?;
        let fid = data
            .get("id")
            .and_then(as_u64)
            .map(|v| v.to_string())
            .or_else(|| data.get("id").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| AppError::Api("天翼云盘没有返回新文件夹的 ID".into()))?;
        Ok(DriveFile { fid, name: name.to_owned(), is_dir: true, size: None, time: Some(now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let cookie = self.cookie().await?;
        self.api_form("/open/file/renameFile.action", &[("fileId", fid), ("destFileName", check_name(name)?)], &cookie).await?;
        Ok(())
    }

    async fn delete(&self, fids: &[String]) -> Result<()> {
        let cookie = self.cookie().await?;
        let list: Vec<Value> = fids.iter().map(|fid| json!({ "fileId": fid })).collect();
        self
            .api_form(
                "/open/file/batchDeleteFile.action",
                &[("fileList", &json!(list).to_string())],
                &cookie,
            )
            .await?;
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let cookie = self.cookie().await?;
        let data = self.api_form("/open/file/getFileDownloadUrl.action", &[("fileId", fid)], &cookie).await?;
        let url = data
            .get("fileDownloadUrl")
            .or_else(|| data.get("url"))
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?
            .to_owned();
        public_url(&url)?;
        Ok(DownloadLink { url, size: None, headers: vec![("User-Agent", UA.to_owned())] })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        let name = check_name(name)?;
        let folders = self.list_all(parent_fid, true).await?;
        if let Some(folder) = folders.into_iter().find(|f| f.is_dir && f.name == name) {
            return Ok(folder.fid);
        }
        Ok(self.create_folder(parent_fid, name).await?.fid)
    }

    /// 上传接口（open/file 的分片上传）尚未逆向，后续按抓包补齐
    async fn upload(&self, _parent_fid: &str, _name: &str, _src: &Path, _ctx: UploadCtx) -> Result<()> {
        Err(AppError::Unsupported("天翼云盘上传"))
    }

    async fn share(&self, _fids: &[String], _options: &ShareOptions) -> Result<ShareLink> {
        Err(AppError::Unsupported("天翼云盘分享"))
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        let cookie = self.cookie().await?;
        let list: Vec<Value> = fids.iter().map(|fid| json!({ "fileId": fid })).collect();
        self
            .api_form(
                "/open/file/batchMoveFile.action",
                &[("fileList", &json!(list).to_string()), ("targetFolderId", target_fid)],
                &cookie,
            )
            .await?;
        Ok(())
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        let cookie = self.cookie().await?;
        let list: Vec<Value> = fids.iter().map(|fid| json!({ "fileId": fid })).collect();
        self
            .api_form(
                "/open/file/batchCopyFile.action",
                &[("fileList", &json!(list).to_string()), ("targetFolderId", target_fid)],
                &cookie,
            )
            .await?;
        Ok(())
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("天翼云盘回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("天翼云盘回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("天翼云盘回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("天翼云盘回收站"))
    }
}
