//! 蓝奏云（蓝奏云优享版 ilanzou 网页接口），凭据是账号和密码，登录换 appToken。
//!
//! fid 编码成 "f{fileId}" / "d{folderId}"，根目录是 "d-1"。
//! 所有请求的 URL 都带公共参数（uuid、devType、timestamp 等），timestamp 是
//! AES-ECB（固定密钥 lanZouY-disk-app）加密当前毫秒时间戳后的十六进制串；
//! 下载直链的 downloadId/auth 也用同一方式加密 "<fileId>|<userId>" 等字符串。

use std::sync::Mutex;
use std::time::Duration;

use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use async_trait::async_trait;
use base64::Engine;
use md5::{Digest, Md5};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::codec::{BytesCodec, FramedRead};

use super::{DownloadLink, Drive, DriveFile, Quota, ShareDownload, UploadCtx, UploadProgress, now_time, public_url, share_session};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;
const API: &str = "https://apis.ilanzou.com";
/// 分享接口在另一个子域上，且 devModel 用 Chrome
const SHARE_API: &str = "https://apix.ilanzou.com";
const WEB_SITE: &str = "https://www.ilanzou.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                  Chrome/131.0.0.0 Safari/537.36";
/// AES-ECB 时间戳签名的固定密钥
const AES_KEY: &str = "lanZouY-disk-app";
const DEV_TYPE: &str = "6";
const DEV_MODEL: &str = "chrome";
const DEV_VERSION: &str = "125";
const PAGE_SIZE: usize = 60;
const ROOT_FOLDER: &str = "-1";
/// 上传接口的 fileSize 单位是 KiB
const MB: u64 = 1024 * 1024;
const PART_SIZE: u64 = 8 * MB;
const QINIU_UPLOAD: &str = "https://upload.qiniup.com";
const QINIU_BUCKET: &str = "wpanstore-lanzou";
const PART_TIMEOUT: Duration = Duration::from_secs(600);
/// 转存任务每秒查一次进度，最多等 1 分钟
const TRANSFER_POLL: Duration = Duration::from_secs(1);
const TRANSFER_MAX_POLLS: usize = 60;

pub struct Lanzou {
    http: reqwest::Client,
    uuid: String,
    token: Mutex<String>,
    /// 下载直链的签名要用 userId，登录后从账号信息里拿到
    user_id: Mutex<String>,
    /// 经典蓝奏云（lanzou*.com）的分享链接走页面解析，和优享版接口无关
    classic: super::lanzou_classic::Classic,
}

impl Lanzou {
    pub async fn login(http: reqwest::Client, credentials: &Credentials) -> Result<Self> {
        let account = credentials.get("account").map(|s| s.trim()).filter(|s| !s.is_empty());
        let password = credentials.get("password").map(|s| s.as_str()).filter(|s| !s.is_empty());
        let (Some(account), Some(password)) = (account, password) else {
            return Err(AppError::Invalid("请填写蓝奏云的账号和密码".into()));
        };
        if password.contains(|c: char| c.is_control()) {
            return Err(AppError::Invalid("密码不能包含控制字符".into()));
        }
        let drive = Self {
            http,
            uuid: uuid::Uuid::new_v4().to_string(),
            token: Mutex::default(),
            user_id: Mutex::default(),
            classic: super::lanzou_classic::Classic::new()?,
        };
        let login: LoginData = drive
            .post_json("/unproved/login", false, json!({ "loginName": account, "loginPwd": password }))
            .await
            .map_err(|err| match err {
                // 优享版（ilanzou.com）和经典版（lanzou.com / woozooo.com）是两套账号，互不通用
                AppError::Api(message) if message.contains("账号不存在") => AppError::Auth(format!(
                    "{message}。这里登录的是蓝奏云优享版（www.ilanzou.com）；经典版蓝奏云（lanzou.com）的账号不能在这里登录"
                )),
                other => other,
            })?;
        if login.app_token.len() < 16 {
            return Err(AppError::Auth("登录成功但没有拿到有效的令牌，请检查账号密码".into()));
        }
        *drive.token.lock().expect("token lock") = login.app_token;
        let info: AccountMap = drive.get_json("/proved/user/account/map", true, &[]).await?;
        let user_id = info
            .user_id
            .filter(|id| !id.is_empty() && id != "0")
            .ok_or_else(|| AppError::Auth("没有拿到用户 ID，登录可能已失效".into()))?;
        *drive.user_id.lock().expect("user lock") = user_id;
        Ok(drive)
    }

    /// 上传文件到七牛；大文件走分片；轮询 results 拿 fileId
    async fn upload_inner(&self, folder_id: &str, name: &str, src: &std::path::Path, ctx: &UploadCtx) -> Result<()> {
        let meta = tokio::fs::metadata(src).await?;
        let size = meta.len();
        if size == 0 {
            return Err(AppError::Invalid("不能上传空文件".into()));
        }
        // 整文件 MD5 是纯 CPU + 阻塞读：放 spawn_blocking，不占 runtime worker 线程
        let md5 = {
            let progress = std::sync::Arc::clone(&ctx.progress);
            let cancel = ctx.cancel.clone();
            let src = src.to_path_buf();
            tokio::task::spawn_blocking(move || md5_hex(&src, size, progress.as_ref(), &cancel))
                .await
                .map_err(|e| AppError::Internal(format!("哈希线程失败：{e}")))?
        };
        let pre: UploadTokenData = self
            .post_json(
                "/proved/7n/getUpToken",
                true,
                json!({
                    "fileId": "",
                    "fileName": name,
                    // 该接口的 fileSize 单位是 KiB，向上取整且最小 1
                    "fileSize": size.div_ceil(1024).max(1),
                    "folderId": folder_id,
                    "md5": md5,
                    "type": 1,
                }),
            )
            .await?;
        if pre.up_token == "-1" {
            // 秒传成功
            (ctx.checkpoint)(None);
            return Ok(());
        }
        if pre.up_token.is_empty() {
            return Err(AppError::Api("没有拿到上传凭据".into()));
        }
        let up_token = pre.up_token.clone();
        let account = self.user_id.lock().expect("user lock").clone();
        let key = format!(
            "disk/{}",
            chrono::Local::now().format("%Y/%m/%d")
        ) + &format!("/{account}/{}.rar", chrono::Utc::now().timestamp_millis());

        let token = if size <= PART_SIZE {
            // 单次表单直传（OSS 阶段不带 appToken）
            let body = reqwest::Body::wrap_stream(FramedRead::new(
                tokio::fs::File::open(src).await?,
                BytesCodec::new(),
            ));
            let form = reqwest::multipart::Form::new()
                .text("token", up_token.clone())
                .text("key", key.clone())
                .text("fname", name.to_owned())
                .part(
                    "file",
                    reqwest::multipart::Part::stream(body)
                        .file_name(name.to_owned())
                        .mime_str("application/octet-stream")
                        .map_err(|e| AppError::Internal(format!("MIME 解析失败：{e}")))?,
                );
            let response = tokio::select! {
                response = self.http.post(QINIU_UPLOAD).multipart(form).send() => response?,
                () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
            };
            let status = response.status();
            let bytes = response.bytes().await?;
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| AppError::Api(format!("蓝奏云上传失败（HTTP {status}）")))?;
            value.get("token").and_then(Value::as_str).unwrap_or_default().to_owned()
        } else {
            // 七牛分片直传：Authorization: UpToken <token>
            let auth = format!("UpToken {up_token}");
            let object_key = base64_url(&key);
            let base = format!("{QINIU_UPLOAD}/buckets/{QINIU_BUCKET}/objects/{object_key}/uploads");
            let init_response = tokio::select! {
                response = self.http.post(&base).timeout(PART_TIMEOUT).header("Authorization", &auth).send() => response?,
                () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
            };
            let init_status = init_response.status();
            let init_bytes = init_response.bytes().await?;
            let init: Value = serde_json::from_slice(&init_bytes)
                .map_err(|_| AppError::Api(format!("创建分片上传失败（HTTP {init_status}）")))?;
            let upload_id = init
                .get("uploadId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Api("没有拿到分片上传 ID".into()))?
                .to_owned();

            let mut parts = Vec::new();
            let mut file = tokio::fs::File::open(src).await?;
            let mut offset = 0u64;
            let mut number = 1u32;
            while offset < size {
                if ctx.cancel.is_cancelled() {
                    return Err(AppError::Cancelled);
                }
                let len = size.saturating_sub(offset).min(PART_SIZE);
                let mut buf = vec![0u8; len as usize];
                file.seek(std::io::SeekFrom::Start(offset)).await?;
                file.read_exact(&mut buf).await?;
                let part_url = format!("{base}/{upload_id}/{number}");
                let part_response = tokio::select! {
                    response = self
                        .http
                        .put(&part_url)
                        .timeout(PART_TIMEOUT)
                        .header("Authorization", &auth)
                        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                        .body(buf)
                        .send() => response?,
                    () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
                };
                let part_status = part_response.status();
                let part_bytes = part_response.bytes().await?;
                let part_value: Value = serde_json::from_slice(&part_bytes)
                    .map_err(|_| AppError::Api(format!("上传分片 {number} 失败（HTTP {part_status}）")))?;
                let etag = part_value
                    .get("etag")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| AppError::Api(format!("分片 {number} 没有返回校验值")))?
                    .to_owned();
                parts.push(json!({ "partNumber": number, "etag": etag }));
                offset += len;
                number += 1;
                (ctx.progress)(UploadProgress::Uploading(offset.min(size)));
            }
            (ctx.progress)(UploadProgress::Uploading(size));
            let commit_response = tokio::select! {
                response = self
                    .http
                    .post(format!("{base}/{upload_id}"))
                    .timeout(PART_TIMEOUT)
                    .header("Authorization", &auth)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .json(&json!({ "fname": name, "parts": parts }))
                    .send() => response?,
                () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
            };
            let commit_status = commit_response.status();
            let commit_bytes = commit_response.bytes().await?;
            let commit: Value = serde_json::from_slice(&commit_bytes)
                .map_err(|_| AppError::Api(format!("合并分片失败（HTTP {commit_status}）")))?;
            commit.get("token").and_then(Value::as_str).unwrap_or_default().to_owned()
        };
        if token.is_empty() {
            return Err(AppError::Api("上传完成但没有拿到回执".into()));
        }
        // 轮询上传结果拿 fileId（该接口不带 appToken，tokenTime 每次取当前时间做去重窗口）
        for _ in 0..30 {
            let time_format = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
            let url = self.build_url(
                &format!("{API}/unproved/7n/results"),
                None,
                true,
                &[("tokenList", token.clone()), ("tokenTime", time_format)],
                None,
            );
            let response = self.http.post(url).headers(self.headers(false)).send().await?;
            let status = response.status();
            let bytes = response.bytes().await?;
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| AppError::Api(format!("蓝奏云上传结果无法解析（HTTP {status}）")))?;
            let done = value
                .get("list")
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(|item| item.get("status").and_then(Value::as_i64))
                .map(|status| status == 1)
                .unwrap_or(false);
            if done {
                let file_id = value
                    .pointer("/list/0/fileId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if file_id.is_empty() {
                    return Err(AppError::Api("上传完成但没有拿到文件 ID".into()));
                }
                (ctx.checkpoint)(None);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(AppError::Api("上传仍在后台处理，请稍后刷新查看".into()))
    }
}

impl Lanzou {
    fn token(&self) -> String {
        self.token.lock().expect("token lock").clone()
    }

    /// 分享列表单页（匿名，apix 子域，devModel 用 Chrome）；offset 是页码
    async fn share_list(&self, share_id: &str, folder_id: &str) -> Result<Vec<Item>> {
        let mut query = vec![
            format!("uuid={}", enc(&self.uuid)),
            format!("devType={DEV_TYPE}"),
            format!("devCode={}", enc(&self.uuid)),
            "devModel=Chrome".to_owned(),
            format!("devVersion={DEV_VERSION}"),
            "appVersion=".to_owned(),
            format!("timestamp={}", aes_hex(&chrono::Utc::now().timestamp_millis().to_string())),
            "extra=2".to_owned(),
            format!("shareId={}", enc(share_id)),
        ];
        // folderId 为空时返回分享根条目
        if !folder_id.is_empty() {
            query.push(format!("folderId={}", enc(folder_id)));
        }
        query.push("offset=1".to_owned());
        query.push(format!("limit={PAGE_SIZE}"));
        let url = format!("{SHARE_API}/unproved/share/list?{}", query.join("&"));
        let response = self.http.get(url).headers(self.headers(false)).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let envelope = Self::checked(&bytes, status)?;
        let data = envelope.data.unwrap_or(Value::Null);
        let list = data.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|item| serde_json::from_value(item.clone()).ok())
            .collect())
    }

    /// 分享接口的 URL：apix 子域，devModel 用 Chrome，参数带 shareId
    fn build_share_url(
        &self,
        path: &str,
        share_id: &str,
        params: &[(&str, String)],
        timestamp: Option<String>,
    ) -> String {
        let ts = timestamp.unwrap_or_else(|| aes_hex(&chrono::Utc::now().timestamp_millis().to_string()));
        let mut query = vec![
            format!("uuid={}", enc(&self.uuid)),
            format!("devType={DEV_TYPE}"),
            format!("devCode={}", enc(&self.uuid)),
            "devModel=Chrome".to_owned(),
            format!("devVersion={DEV_VERSION}"),
            "appVersion=".to_owned(),
            format!("timestamp={ts}"),
            "extra=2".to_owned(),
            format!("shareId={}", enc(share_id)),
        ];
        for (name, value) in params {
            query.push(format!("{name}={}", enc(value)));
        }
        format!("{path}?{}", query.join("&"))
    }

    /// 公共 query：uuid / devType / devCode / devModel / devVersion / appVersion / timestamp…
    fn build_url(
        &self,
        path: &str,
        token: Option<&str>,
        extra: bool,
        params: &[(&str, String)],
        timestamp: Option<String>,
    ) -> String {
        let ts = timestamp.unwrap_or_else(|| aes_hex(&chrono::Utc::now().timestamp_millis().to_string()));
        let mut query = vec![
            format!("uuid={}", enc(&self.uuid)),
            format!("devType={DEV_TYPE}"),
            format!("devCode={}", enc(&self.uuid)),
            format!("devModel={DEV_MODEL}"),
            format!("devVersion={DEV_VERSION}"),
            "appVersion=".to_owned(),
            format!("timestamp={ts}"),
        ];
        if let Some(token) = token {
            query.push(format!("appToken={}", enc(token)));
        }
        if extra {
            query.push("extra=2".to_owned());
        }
        for (name, value) in params {
            query.push(format!("{name}={}", enc(value)));
        }
        format!("{path}?{}", query.join("&"))
    }

    fn headers(&self, json: bool) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::USER_AGENT, reqwest::header::HeaderValue::from_static(UA));
        headers.insert(reqwest::header::ORIGIN, reqwest::header::HeaderValue::from_static(WEB_SITE));
        headers.insert(
            reqwest::header::REFERER,
            reqwest::header::HeaderValue::from_static("https://www.ilanzou.com/"),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/plain, */*"),
        );
        // 该站 WAF 会对"裸"HTTP 客户端返回空列表，需要补全浏览器提示头
        headers.insert(
            "sec-ch-ua",
            reqwest::header::HeaderValue::from_static(
                "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
            ),
        );
        headers.insert("sec-ch-ua-mobile", reqwest::header::HeaderValue::from_static("?0"));
        headers.insert("sec-ch-ua-platform", reqwest::header::HeaderValue::from_static("\"Windows\""));
        headers.insert("sec-fetch-dest", reqwest::header::HeaderValue::from_static("empty"));
        headers.insert("sec-fetch-mode", reqwest::header::HeaderValue::from_static("cors"));
        headers.insert("sec-fetch-site", reqwest::header::HeaderValue::from_static("same-site"));
        if json {
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json; charset=utf-8"),
            );
        }
        headers
    }

    fn check(code: Option<i64>, message: Option<String>) -> Result<()> {
        if code == Some(0) || code.is_none() {
            return Ok(());
        }
        let message = message.filter(|m| !m.is_empty()).unwrap_or_else(|| "蓝奏云接口返回错误".into());
        Err(AppError::Api(format!("{message}（code {}）", code.unwrap_or_default())))
    }

    /// 解析响应并检查 code；失败时把原始返回打到日志，方便对照是哪个接口、什么原因
    fn checked(bytes: &[u8], status: reqwest::StatusCode) -> Result<Envelope> {
        let mut envelope = Self::envelope(bytes, status)?;
        if let Err(err) = Self::check(envelope.code, envelope.message.take()) {
            let raw = String::from_utf8_lossy(bytes);
            let raw: String = raw.chars().take(800).collect();
            eprintln!("[allpan] 蓝奏云接口失败（HTTP {status}）：{raw}");
            return Err(err);
        }
        Ok(envelope)
    }

    fn envelope(bytes: &[u8], status: reqwest::StatusCode) -> Result<Envelope> {
        serde_json::from_slice(bytes).map_err(|_| {
            if status.is_success() {
                AppError::Api("蓝奏云返回了无法识别的内容，可能是登录已失效".into())
            } else {
                AppError::Api(format!("蓝奏云请求失败（HTTP {status}）"))
            }
        })
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        has_token: bool,
        params: &[(&str, String)],
    ) -> Result<T> {
        let token = if has_token { Some(self.token()) } else { None };
        let url = self.build_url(&format!("{API}{path}"), token.as_deref(), true, params, None);
        let response = self.http.get(url).headers(self.headers(false)).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let envelope = Self::checked(&bytes, status)?;
        Ok(serde_json::from_value(envelope.data.unwrap_or(Value::Null))?)
    }

    async fn post_json<T: DeserializeOwned>(
        &self,
        path: &str,
        has_token: bool,
        body: Value,
    ) -> Result<T> {
        let token = if has_token { Some(self.token()) } else { None };
        let url = self.build_url(&format!("{API}{path}"), token.as_deref(), true, &[], None);
        let response = self
            .http
            .post(url)
            .headers(self.headers(true))
            .body(body.to_string())
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let envelope = Self::checked(&bytes, status)?;
        Ok(serde_json::from_value(envelope.data.unwrap_or(Value::Null))?)
    }

    /// 带登录态的请求，返回整个响应 JSON（转存接口的 transferKey 位置不固定）
    async fn request_raw(&self, path: &str, params: &[(&str, String)], body: Option<Value>) -> Result<Value> {
        let token = self.token();
        let url = self.build_url(&format!("{API}{path}"), Some(&token), true, params, None);
        let request = match body {
            Some(body) => self.http.post(url).headers(self.headers(true)).body(body.to_string()),
            None => self.http.get(url).headers(self.headers(false)),
        };
        let response = request.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        Self::checked(&bytes, status)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// 分页列出目录（offset 是页码，从 1 开始）
    async fn list_folder(&self, folder_id: &str) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        for page in 1..=super::MAX_LIST_PAGES {
            let page_data: ListData = self
                .get_json(
                    "/proved/record/file/list",
                    true,
                    &[
                        ("offset", page.to_string()),
                        ("limit", PAGE_SIZE.to_string()),
                        ("folderId", folder_id.to_owned()),
                        ("type", "0".to_owned()),
                    ],
                )
                .await?;
            let count = page_data.list.len();
            let total_page = page_data.total_page.unwrap_or(0);
            items.extend(page_data.list);
            if count < PAGE_SIZE || (total_page > 0 && page as i64 >= total_page) {
                break;
            }
            if page == super::MAX_LIST_PAGES {
                return Err(super::too_many_pages(page));
            }
        }
        Ok(items)
    }
}

#[async_trait]
impl Drive for Lanzou {
    async fn quota(&self) -> Result<Quota> {
        let map: AccountMap = self.get_json("/proved/user/account/map", true, &[]).await?;
        // 单位 KiB
        Ok(Quota {
            used: map.used_size.unwrap_or(0) * 1024,
            total: (map.total_size.unwrap_or(0) + map.vip_size.unwrap_or(0) + map.reward_size.unwrap_or(0)) * 1024,
        })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let folder_id = fid.strip_prefix('d').unwrap_or(fid);
        let items = self.list_folder(folder_id).await?;
        let mut seen = std::collections::HashSet::new();
        Ok(items
            .into_iter()
            .filter_map(|item| {
                if item.file_type.unwrap_or(0) == 2 {
                    let id = item.folder_id.filter(|id| !id.is_empty() && id != "0")?;
                    let fid = format!("d{id}");
                    if !seen.insert(fid.clone()) {
                        return None;
                    }
                    Some(DriveFile {
                        fid,
                        name: item.folder_name.unwrap_or_default(),
                        is_dir: true,
                        size: None,
                        time: item.upd_time.as_deref().or(item.add_time.as_deref()).and_then(format_local),
                    })
                } else {
                    let id = item.file_id.filter(|id| !id.is_empty() && id != "0")?;
                    let fid = format!("f{id}");
                    if !seen.insert(fid.clone()) {
                        return None;
                    }
                    Some(DriveFile {
                        fid,
                        name: item.file_name.unwrap_or_default(),
                        is_dir: false,
                        // fileSize 单位是 KiB
                        size: Some(item.file_size.unwrap_or(0) * 1024),
                        time: item.upd_time.as_deref().or(item.add_time.as_deref()).and_then(format_local),
                    })
                }
            })
            .collect())
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let parent = parent_fid.strip_prefix('d').unwrap_or(parent_fid);
        let created: FolderSaveData = self
            .post_json(
                "/proved/file/folder/save",
                true,
                json!({ "folderDesc": "", "folderId": parent, "folderName": name }),
            )
            .await?;
        let id = created
            .list
            .first()
            .and_then(|item| item.id.clone())
            .filter(|id| !id.is_empty() && id != "0")
            .ok_or_else(|| AppError::Api("没有拿到新文件夹的 ID".into()))?;
        Ok(DriveFile {
            fid: format!("d{id}"),
            name: name.to_owned(),
            is_dir: true,
            size: None,
            time: Some(now_time()),
        })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        if let Some(folder_id) = fid.strip_prefix('d') {
            self.post_json::<Value>(
                "/proved/file/folder/edit",
                true,
                json!({ "folderDesc": "", "folderId": folder_id, "folderName": name }),
            )
            .await?;
        } else if let Some(file_id) = fid.strip_prefix('f') {
            self.post_json::<Value>(
                "/proved/file/edit",
                true,
                json!({ "fileDesc": "", "fileId": file_id, "fileName": name }),
            )
            .await?;
        } else {
            return Err(AppError::Invalid(format!("无效的文件标识：{fid}")));
        }
        Ok(())
    }

    /// 蓝奏云删除是彻底删除（没有回收站）
    async fn delete(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let (folders, files) = split_kinds(fids);
        self.post_json::<Value>(
            "/proved/file/delete",
            true,
            json!({ "folderIds": folders.join(","), "fileIds": files.join(","), "status": 0 }),
        )
        .await?;
        Ok(())
    }

    /// 下载直链：downloadId / auth 都是 AES 加密串；响应可能是 302 跳转或 JSON
    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let Some(file_id) = fid.strip_prefix('f') else {
            return Err(AppError::Invalid("文件夹没有下载地址".into()));
        };
        let user_id = self.user_id.lock().expect("user lock").clone();
        if user_id.is_empty() {
            return Err(AppError::Auth("登录已失效，请重新添加网盘".into()));
        }
        let ts = chrono::Utc::now().timestamp_millis().to_string();
        let enc_ts = aes_hex(&ts);
        let url = self.build_url(
            &format!("{API}/unproved/file/redirect"),
            Some(&self.token()),
            false,
            &[
                ("enable", "1".to_owned()),
                ("downloadId", aes_hex(&format!("{file_id}|{user_id}"))),
                ("auth", aes_hex(&format!("{file_id}|{ts}"))),
                ("timestamp", enc_ts.clone()),
            ],
            Some(enc_ts),
        );
        // 该接口用 302 Location 给直链，不能自动跟随（账号共用的客户端会跟随跳转）
        let response = self.classic.client().get(url).headers(self.headers(false)).send().await?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
            let resolved = reqwest::Url::parse(&format!("{API}/"))
                .and_then(|base| base.join(location))
                .map_err(|_| AppError::Api("下载地址无效".into()))?
                .to_string();
            public_url(&resolved)?;
            return Ok(DownloadLink {
                url: resolved,
                size: None,
                headers: vec![("Referer", WEB_SITE.to_owned())],
            });
        }
        let bytes = response.bytes().await?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| AppError::Api("蓝奏云下载响应无法解析".into()))?;
        let message = value.get("message").or_else(|| value.get("msg")).and_then(Value::as_str);
        if let Err(err) = Self::check(value.get("code").and_then(Value::as_i64), message.map(str::to_owned)) {
            eprintln!("[allpan] 蓝奏云下载接口失败：{}", value.to_string().chars().take(800).collect::<String>());
            return Err(err);
        }
        let file_url = value
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/data/url").and_then(Value::as_str))
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(file_url)?;
        Ok(DownloadLink {
            url: file_url.to_owned(),
            size: None,
            headers: vec![("Referer", WEB_SITE.to_owned())],
        })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        super::ensure_folder_by_list(self, parent_fid, name).await
    }

    /// 上传：getUpToken（upToken=-1 表示秒传）→ 七牛单次表单 / 分片直传 → 轮询 results 拿 fileId
    async fn upload(&self, parent_fid: &str, name: &str, src: &std::path::Path, ctx: UploadCtx) -> Result<()> {
        let folder_id = parent_fid.strip_prefix('d').unwrap_or(parent_fid).to_owned();
        Lanzou::upload_inner(self, &folder_id, name, src, &ctx).await
    }

    async fn share(&self, _fids: &[String], _options: &super::ShareOptions) -> Result<super::ShareLink> {
        Err(AppError::Unsupported("蓝奏云分享"))
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let (folders, files) = split_kinds(fids);
        let target = target_fid.strip_prefix('d').unwrap_or(target_fid);
        let target = if target.is_empty() { ROOT_FOLDER } else { target };
        self.post_json::<Value>(
            "/proved/file/folder/move",
            true,
            json!({ "folderIds": folders.join(","), "fileIds": files.join(","), "targetId": target }),
        )
        .await?;
        Ok(())
    }

    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("蓝奏云复制"))
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("蓝奏云回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("蓝奏云回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("蓝奏云回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("蓝奏云回收站"))
    }

    async fn open_share(&self, share_id: &str, _password: Option<&str>) -> Result<super::OpenedShare> {
        if share_id.starts_with(crate::share_link::LANZOU_CLASSIC) {
            return self.classic.open(share_id, _password).await;
        }
        // 分享列表匿名可用；先探一次根目录校验链接有效性
        let files = self.share_list(share_id, "").await?;
        if files.is_empty() {
            return Err(AppError::Api("分享不存在或已被取消".into()));
        }
        Ok(super::OpenedShare {
            title: share_id.to_owned(),
            session: serde_json::to_string(&ShareSession { share_id: share_id.to_owned() })?,
            root: String::new(),
        })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        if let Some(classic) = super::lanzou_classic::session(session) {
            return self.classic.list(&classic).await;
        }
        let s: ShareSession = share_session(session)?;
        // 分享根目录的 folderId 为空；子目录直接传它的 folderId
        let folder_id = dir.strip_prefix('d').unwrap_or(dir);
        let items = self.share_list(&s.share_id, folder_id).await?;
        let mut seen = std::collections::HashSet::new();
        Ok(items
            .into_iter()
            .filter_map(|item| {
                if item.file_type.unwrap_or(0) == 2 {
                    let id = item.folder_id.filter(|id| !id.is_empty() && id != "0")?;
                    let fid = format!("d{id}");
                    if !seen.insert(fid.clone()) {
                        return None;
                    }
                    Some(DriveFile {
                        fid,
                        name: item.folder_name.unwrap_or_default(),
                        is_dir: true,
                        size: None,
                        time: item.upd_time.as_deref().or(item.add_time.as_deref()).and_then(format_local),
                    })
                } else {
                    let id = item.file_id.filter(|id| !id.is_empty() && id != "0")?;
                    let fid = format!("f{id}");
                    if !seen.insert(fid.clone()) {
                        return None;
                    }
                    Some(DriveFile {
                        fid,
                        name: item.file_name.unwrap_or_default(),
                        is_dir: false,
                        // fileSize 单位是 KiB
                        size: Some(item.file_size.unwrap_or(0) * 1024),
                        time: item.upd_time.as_deref().or(item.add_time.as_deref()).and_then(format_local),
                    })
                }
            })
            .collect())
    }

    /// 转存：提交后拿到 transferKey 轮询进度，num == 1 表示完成；没有 transferKey 说明已同步完成
    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        if super::lanzou_classic::session(session).is_some() {
            return Err(AppError::Unsupported("经典蓝奏云分享的转存"));
        }
        let s: ShareSession = share_session(session)?;
        let (folders, files) = split_kinds(fids);
        if folders.is_empty() && files.is_empty() {
            return Ok(());
        }
        let target = target_fid.strip_prefix('d').unwrap_or(target_fid);
        let target = if target.is_empty() { ROOT_FOLDER } else { target };
        let body = json!({
            "targetFileId": files.join(","),
            "targetFolderId": folders.join(","),
            "folderId": target,
            "shareId": s.share_id,
        });
        let data = self.request_raw("/proved/file/transfer", &[], Some(body)).await?;
        let key = ["/data/transferKey", "/map/transferKey", "/transferKey", "/data"]
            .iter()
            .find_map(|p| data.pointer(p).and_then(Value::as_str).filter(|k| !k.is_empty()))
            .map(str::to_owned);
        let Some(key) = key else { return Ok(()) };
        for _ in 0..TRANSFER_MAX_POLLS {
            tokio::time::sleep(TRANSFER_POLL).await;
            let data = self.request_raw("/proved/file/transfer/num", &[("transferKey", key.clone())], None).await?;
            if data.pointer("/map/num").and_then(Value::as_i64) == Some(1) {
                return Ok(());
            }
        }
        Err(AppError::Api("蓝奏云转存仍在处理中，请稍后到网盘里查看".into()))
    }

    /// 分享文件直链（匿名可用）：downloadId = AES('<fileId>|<userId>')，userId 未登录传空串
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        if let Some(classic) = super::lanzou_classic::session(session) {
            return self.classic.download(&classic, fid).await;
        }
        let s: ShareSession = share_session(session)?;
        let Some(file_id) = fid.strip_prefix('f') else {
            return Err(AppError::Invalid("文件夹没有下载地址".into()));
        };
        // 登录态下用当前账号的 userId，未登录传空串
        let user_id = self.user_id.lock().expect("user lock").clone();
        let ts = chrono::Utc::now().timestamp_millis().to_string();
        let enc_ts = aes_hex(&ts);
        let url = self.build_share_url(
            &format!("{SHARE_API}/unproved/file/redirect"),
            &s.share_id,
            &[
                ("downloadId", aes_hex(&format!("{file_id}|{user_id}"))),
                ("enable", "1".to_owned()),
                ("timestamp", enc_ts.clone()),
                ("auth", aes_hex(&format!("{file_id}|{ts}"))),
            ],
            Some(enc_ts),
        );
        // 该接口用 302 Location 给直链，不能自动跟随（账号共用的客户端会跟随跳转）
        let response = self.classic.client().get(url).headers(self.headers(false)).send().await?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
            let resolved = reqwest::Url::parse(&format!("{SHARE_API}/"))
                .and_then(|base| base.join(location))
                .map_err(|_| AppError::Api("下载地址无效".into()))?
                .to_string();
            public_url(&resolved)?;
            return Ok(ShareDownload {
                link: DownloadLink {
                    url: resolved,
                    size: None,
                    headers: vec![("Referer", WEB_SITE.to_owned())],
                },
                cleanup: None,
            });
        }
        let bytes = response.bytes().await?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| AppError::Api("蓝奏云下载响应无法解析".into()))?;
        let message = value.get("message").or_else(|| value.get("msg")).and_then(Value::as_str);
        if let Err(err) = Self::check(value.get("code").and_then(Value::as_i64), message.map(str::to_owned)) {
            eprintln!("[allpan] 蓝奏云下载接口失败：{}", value.to_string().chars().take(800).collect::<String>());
            return Err(err);
        }
        let file_url = value
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/data/url").and_then(Value::as_str))
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(file_url)?;
        Ok(ShareDownload {
            link: DownloadLink {
                url: file_url.to_owned(),
                size: None,
                headers: vec![("Referer", WEB_SITE.to_owned())],
            },
            cleanup: None,
        })
    }
}

fn split_kinds(fids: &[String]) -> (Vec<String>, Vec<String>) {
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for fid in fids {
        if let Some(id) = fid.strip_prefix('d') {
            folders.push(id.to_owned());
        } else if let Some(id) = fid.strip_prefix('f') {
            files.push(id.to_owned());
        }
    }
    (folders, files)
}

fn md5_hex(
    path: &std::path::Path,
    size: u64,
    progress: &(dyn Fn(UploadProgress) + Send + Sync),
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    let (mut read_total, mut reported) = (0u64, 0u64);
    (progress)(UploadProgress::Hashing(0));
    loop {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let n = std::io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read_total += n as u64;
        if read_total - reported >= 16 * MB {
            (progress)(UploadProgress::Hashing(read_total));
            reported = read_total;
        }
    }
    if read_total != size {
        return Err(AppError::Invalid("文件在上传期间被修改，请重试".into()));
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 七牛对象键要 URL-safe Base64（保留填充）
fn base64_url(value: &str) -> String {
    base64::engine::general_purpose::URL_SAFE.encode(value.as_bytes())
}

/// AES-ECB（固定密钥）+ PKCS7 填充，输出十六进制
fn aes_hex(plain: &str) -> String {
    let mut data = plain.as_bytes().to_vec();
    let pad = 16 - (data.len() % 16);
    data.extend(std::iter::repeat_n(pad as u8, pad));
    let cipher = aes::Aes128::new_from_slice(AES_KEY.as_bytes()).expect("固定密钥长度合法");
    for block in data.chunks_mut(16) {
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
    }
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn enc(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC)
        .to_string()
        .replace("%3A", ":")
}

/// ilanzou 的时间字段是毫秒时间戳字符串
fn format_local(value: &str) -> Option<String> {
    let secs = value.trim().parse::<i64>().ok()? / 1000;
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
}

#[derive(Deserialize)]
struct Envelope {
    code: Option<i64>,
    // 部分接口的错误文案放在 msg 里
    #[serde(alias = "msg")]
    message: Option<String>,
    #[serde(default)]
    data: Option<Value>,
}

/// 分享访问凭据，前端原样传回
#[derive(Serialize, Deserialize)]
struct ShareSession {
    share_id: String,
}

#[derive(Deserialize)]
struct LoginData {
    #[serde(default, rename = "appToken")]
    app_token: String,
}

#[derive(Deserialize)]
struct UploadTokenData {
    #[serde(default, rename = "upToken")]
    up_token: String,
}

#[derive(Deserialize)]
struct AccountMap {
    #[serde(default, rename = "userId", deserialize_with = "super::lenient::opt_id")]
    user_id: Option<String>,
    #[serde(default, rename = "usedSize")]
    used_size: Option<u64>,
    #[serde(default, rename = "totalSize")]
    total_size: Option<u64>,
    #[serde(default, rename = "vipSize")]
    vip_size: Option<u64>,
    #[serde(default, rename = "rewardSize")]
    reward_size: Option<u64>,
}

#[derive(Deserialize)]
struct ListData {
    #[serde(default)]
    list: Vec<Item>,
    #[serde(default, rename = "totalPage")]
    total_page: Option<i64>,
}

#[derive(Deserialize)]
struct Item {
    #[serde(default, rename = "fileType")]
    file_type: Option<i64>,
    // ID 在 alist 的实现里是整数，这里两种都接受
    #[serde(default, rename = "folderId", deserialize_with = "super::lenient::opt_id")]
    folder_id: Option<String>,
    #[serde(default, rename = "folderName")]
    folder_name: Option<String>,
    #[serde(default, rename = "fileId", deserialize_with = "super::lenient::opt_id")]
    file_id: Option<String>,
    #[serde(default, rename = "fileName")]
    file_name: Option<String>,
    /// 单位 KiB
    #[serde(default, rename = "fileSize", deserialize_with = "super::lenient::opt_u64")]
    file_size: Option<u64>,
    #[serde(default, rename = "updTime")]
    upd_time: Option<String>,
    #[serde(default, rename = "addTime")]
    add_time: Option<String>,
}

#[derive(Deserialize)]
struct FolderSaveData {
    #[serde(default)]
    list: Vec<FolderSaveItem>,
}

#[derive(Deserialize)]
struct FolderSaveItem {
    #[serde(default)]
    id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AES-ECB 加密是确定性的：同一明文同一密钥结果稳定，且输出是 32 位十六进制（16 字节块）
    #[test]
    fn aes_deterministic() {
        let a = aes_hex("1700000000000");
        let b = aes_hex("1700000000000");
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, aes_hex("1700000000001"));
    }

    #[test]
    fn fid_kinds() {
        let (folders, files) = split_kinds(&["d12".into(), "f34".into(), "d56".into(), "x".into()]);
        assert_eq!(folders, vec!["12", "56"]);
        assert_eq!(files, vec!["34"]);
    }

    #[test]
    fn time_formatting() {
        // 毫秒时间戳 → 本地 "YYYY-MM-DD HH:mm"
        let text = format_local("1700000000000").unwrap();
        assert_eq!(text.len(), 16, "{text}");
        assert_eq!(format_local("abc"), None);
    }
}
