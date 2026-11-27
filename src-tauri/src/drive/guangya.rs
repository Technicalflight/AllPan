//! 光鸭云盘：接口参照 YunX（GuangYaApi）。
//!
//! 账号接口在 account.guangyapan.com（OAuth 风格，带一整套 X-Device-* 头），
//! 业务接口在 api.guangyapan.com（Bearer 令牌 + did / dt / traceparent 头）。
//! 根目录的 parentId 是空串，这里用 "root" 代替，免得前端把空 fid 当成未设置。
//! 分享里的 fid 是 "{fileId}:{文件名}"：分享者限制下载时要转存到临时目录，再按名字找回文件。

use std::collections::HashSet;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex;
use tokio_util::codec::{BytesCodec, FramedRead};

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, TIME_FORMAT, UploadCtx,
    UploadProgress, format_time, format_unix, now_time, public_url, share_session,
};
use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

const CLIENT_ID: &str = "aMe-8VSlkrbQXpUR";
const API: &str = "https://api.guangyapan.com";
const ACCOUNT: &str = "https://account.guangyapan.com";
const SITE: &str = "https://www.guangyapan.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const ROOT: &str = "root";
const PAGE_SIZE: u64 = 100;
const MAX_PAGES: usize = 1000;
/// 移动 / 删除 / 转存等异步任务：首次查询前先等一下
const TASK_DELAY: Duration = Duration::from_millis(750);
const TASK_MAX_POLLS: usize = 80;
/// 上传后服务端异步校验内容，这几个业务码表示还在处理
const UPLOAD_PENDING: [&str; 5] = ["145", "146", "147", "155", "163"];
const UPLOAD_MAX_POLLS: usize = 180;
/// 分享者限制下载时，转存到这个目录再取链
const TEMP_DIR: &str = "AllPan临时";
/// 令牌过期前提前这么久刷新
const REFRESH_MARGIN: Duration = Duration::from_secs(300);
/// OSS 分片大小；文件太大时按 10000 片的上限放大
const PART_SIZE: u64 = 16 * 1024 * 1024;
const PART_TIMEOUT: Duration = Duration::from_secs(3600);
/// 账号接口里密码的字段名
const SECRET_FIELD: &str = concat!("pass", "word");
/// OSS 对象键按 / 分段转义
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// 设备标识：deviceId 是 32 位十六进制，deviceSign 形如 "wdi10.{deviceId}{32 位十六进制}"
#[derive(Clone)]
struct Device {
    id: String,
    sign: String,
}

impl Device {
    fn random() -> Self {
        let id = random_hex32();
        let sign = format!("wdi10.{id}{}", random_hex32());
        Self { id, sign }
    }
}

struct Session {
    access: String,
    refresh: String,
    expires_at: Instant,
}

impl Session {
    fn new(tokens: Tokens) -> Self {
        // 没给有效期时按一小时算，过期后服务端返回 401 也会触发刷新
        let ttl = if tokens.expires_in == 0 { 3600 } else { tokens.expires_in };
        Self { access: tokens.access, refresh: tokens.refresh, expires_at: Instant::now() + Duration::from_secs(ttl) }
    }
}

struct Tokens {
    access: String,
    refresh: String,
    expires_in: u64,
}

pub struct GuangYa {
    http: reqwest::Client,
    account_id: String,
    device: Device,
    session: Mutex<Session>,
}

/// 上传用的 OSS 临时凭据
struct OssTarget {
    endpoint: String,
    bucket: String,
    key: String,
    ak: String,
    sk: String,
    sts: String,
}

#[derive(Serialize, Deserialize)]
struct ShareSession {
    share_id: String,
    /// 用提取码换来的分享访问令牌
    access: String,
}

/// 短信登录的会话，由前端原样传回确认接口
#[derive(Serialize, Deserialize)]
pub struct SmsSession {
    device_id: String,
    device_sign: String,
    phone: String,
    verification_id: String,
    is_user: bool,
}

impl GuangYa {
    pub async fn login(http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        let field = |key: &str| credentials.get(key).map(|s| s.trim()).filter(|s| !s.is_empty());
        let device = match (field("deviceId"), field("deviceSign")) {
            (Some(id), Some(sign)) => Device { id: id.to_owned(), sign: sign.to_owned() },
            _ => Device::random(),
        };
        // 保存过 refresh token（短信登录或之前的会话）就直接续期，不用重新输密码
        let tokens = if let Some(refresh) = field("refreshToken") {
            refresh_tokens(&http, &device, refresh).await?
        } else {
            let account = field("account").ok_or_else(|| AppError::Invalid("请填写光鸭云盘账号".into()))?;
            // 密码原样使用，首尾空格也可能是密码的一部分
            let secret = credentials
                .get(SECRET_FIELD)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Invalid("请填写光鸭云盘密码".into()))?;
            sign_in(&http, &device, account, secret).await?
        };
        let drive = Self { http, account_id, device, session: Mutex::new(Session::new(tokens)) };
        // 只保存 refresh token 和设备标识，不长期保存密码
        let refresh = drive.session.lock().await.refresh.clone();
        drive.save(&refresh)?;
        Ok(drive)
    }

    fn save(&self, refresh: &str) -> Result<()> {
        if refresh.is_empty() {
            return Ok(());
        }
        let credentials = Credentials::from([
            ("refreshToken".to_owned(), refresh.to_owned()),
            ("deviceId".to_owned(), self.device.id.clone()),
            ("deviceSign".to_owned(), self.device.sign.clone()),
        ]);
        secrets::save(&self.account_id, &credentials)
    }

    async fn access(&self) -> Result<String> {
        let mut session = self.session.lock().await;
        if Instant::now() + REFRESH_MARGIN >= session.expires_at {
            self.refresh(&mut session).await?;
        }
        Ok(session.access.clone())
    }

    /// 服务端判定令牌失效时调用；并发请求同时失败时只有第一个真正刷新
    async fn renew(&self, stale: &str) -> Result<()> {
        let mut session = self.session.lock().await;
        if session.access == stale {
            self.refresh(&mut session).await?;
        }
        Ok(())
    }

    async fn refresh(&self, session: &mut Session) -> Result<()> {
        let mut tokens = refresh_tokens(&self.http, &self.device, &session.refresh).await?;
        if tokens.refresh.is_empty() {
            tokens.refresh = session.refresh.clone();
        }
        // 服务端已经轮换了 refresh token，先更新内存，保存失败也不能让这个账号就此失效
        if let Err(e) = self.save(&tokens.refresh) {
            eprintln!("[allpan] 光鸭云盘新令牌保存失败，重启后可能需要重新登录：{e}");
        }
        *session = Session::new(tokens);
        Ok(())
    }

    /// 业务接口 POST，返回完整响应（不做业务码判断）；令牌失效时刷新一次再重试
    async fn post(&self, path: &str, body: &Value, auth: bool) -> Result<Value> {
        let mut bearer = if auth { Some(self.access().await?) } else { None };
        for attempt in 0..2 {
            let mut builder = self
                .http
                .post(format!("{API}{path}"))
                .header(header::ACCEPT, "application/json, text/plain, */*")
                .header(header::USER_AGENT, UA)
                .header(header::ORIGIN, SITE)
                .header(header::REFERER, format!("{SITE}/"))
                .header("dt", "4")
                .header("traceparent", traceparent())
                .header("did", &self.device.id)
                .json(body);
            if let Some(bearer) = &bearer {
                builder = builder.bearer_auth(bearer);
            }
            let response = builder.send().await?;
            let status = response.status();
            let bytes = response.bytes().await?;
            let value: Option<Value> = serde_json::from_slice(&bytes).ok();
            let expired = status == StatusCode::UNAUTHORIZED
                || value.as_ref().is_some_and(|v| {
                    matches!(first_str(v, &["error", "code"]).as_str(), "unauthenticated" | "invalid_token" | "token_expired")
                });
            if expired && attempt == 0
                && let Some(stale) = bearer.take()
            {
                self.renew(&stale).await?;
                bearer = Some(self.access().await?);
                continue;
            }
            if expired {
                return Err(AppError::Auth("光鸭云盘登录已失效，请重新登录".into()));
            }
            return value.ok_or_else(|| AppError::Api(format!("光鸭云盘请求失败（HTTP {status}）")));
        }
        Err(AppError::Auth("光鸭云盘登录已失效，请重新登录".into()))
    }

    async fn call(&self, path: &str, body: &Value, action: &str) -> Result<Value> {
        check(self.post(path, body, true).await?, action)
    }

    /// 返回含 taskId 时等任务结束
    async fn wait_task(&self, data: &Value, action: &str) -> Result<()> {
        let task_id = first_str(data, &["taskId"]);
        if task_id.is_empty() {
            return Ok(());
        }
        for _ in 0..TASK_MAX_POLLS {
            tokio::time::sleep(TASK_DELAY).await;
            let data = self.call("/userres/v1/get_task_status", &json!({ "taskId": task_id }), action).await?;
            let status = data.get("status").and_then(as_i64).unwrap_or(0);
            let detail = data.pointer("/detail/code").and_then(as_i64).unwrap_or(0);
            match (status, detail) {
                (2, 0) => return Ok(()),
                (2, _) | (3, _) => {
                    let msg = data.pointer("/detail/msg").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("操作失败");
                    return Err(AppError::Api(format!("光鸭云盘{action}失败：{msg}")));
                }
                _ => {}
            }
        }
        Err(AppError::Api(format!("光鸭云盘{action}仍在处理中，请稍后刷新查看")))
    }

    async fn list_dir(&self, parent: &str) -> Result<Vec<DriveFile>> {
        let parent_id = api_id(parent);
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        for page in 0..MAX_PAGES {
            let body = json!({ "parentId": parent_id, "pageSize": PAGE_SIZE, "orderBy": 0, "sortType": 0, "page": page });
            let data = self.call("/userres/v1/file/get_file_list", &body, "读取目录").await?;
            let items = list_items(&data);
            let before = all.len();
            all.extend(items.iter().filter_map(to_file).filter(|f| seen.insert(f.fid.clone())));
            let total = data.get("total").and_then(as_u64).unwrap_or(0);
            // 没有新条目、已达总数，或没给总数时本页不满，都说明到底了
            let finished = all.len() == before
                || (total > 0 && all.len() as u64 >= total)
                || (total == 0 && (items.len() as u64) < PAGE_SIZE);
            if finished {
                break;
            }
            if page + 1 == MAX_PAGES {
                return Err(super::too_many_pages(MAX_PAGES));
            }
        }
        Ok(all)
    }

    async fn find_dir(&self, parent: &str, name: &str) -> Result<Option<String>> {
        let files = self.list_dir(parent).await?;
        Ok(files.into_iter().find(|f| f.is_dir && f.name == name).map(|f| f.fid))
    }

    /// 转存分享里的文件；fids 是分享里的 "{fileId}:{文件名}"
    async fn restore_share(&self, s: &ShareSession, fids: &[String], target: &str) -> Result<()> {
        let ids: Vec<&str> = fids.iter().map(|f| share_file_id(f)).collect();
        // body 里的 accessToken 是分享访问令牌，Authorization 用账号令牌
        let body = json!({ "accessToken": s.access, "fileIds": ids, "parentId": api_id(target) });
        let data = self.call("/userres/v1/restore_share", &body, "转存").await?;
        self.wait_task(&data, "转存").await
    }

    /// OSS 分片上传：初始化 → 逐片 PUT → 合并；用的是服务端给的 STS 临时凭据
    async fn oss_upload(&self, target: &OssTarget, src: &Path, size: u64, ctx: &UploadCtx) -> Result<()> {
        let init = self.oss_send(target, Method::POST, "?uploads", reqwest::Body::from(Vec::new()), 0, ctx).await?;
        let text = init.text().await?;
        let upload_id = xml_tag(&text, "UploadId").ok_or_else(|| AppError::Api("OSS 没有返回分片上传 ID".into()))?;
        // OSS 最多 10000 片
        let part_size = PART_SIZE.max(size.div_ceil(9000));
        let count = size.div_ceil(part_size).max(1);
        let mut etags = Vec::with_capacity(count as usize);
        let mut done = 0u64;
        for index in 0..count {
            let start = index * part_size;
            let len = (size - start).min(part_size);
            let mut file = tokio::fs::File::open(src).await?;
            file.seek(SeekFrom::Start(start)).await?;
            let progress = Arc::clone(&ctx.progress);
            let base = done;
            let mut sent = 0u64;
            let stream = FramedRead::new(file.take(len), BytesCodec::new()).map(move |chunk| {
                if let Ok(bytes) = &chunk {
                    sent += bytes.len() as u64;
                    progress(UploadProgress::Uploading(base + sent));
                }
                chunk
            });
            let sub = format!("?partNumber={}&uploadId={upload_id}", index + 1);
            let response = self.oss_send(target, Method::PUT, &sub, reqwest::Body::wrap_stream(stream), len, ctx).await?;
            let etag = response
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| AppError::Api("OSS 没有返回分片的 ETag".into()))?;
            etags.push(etag.to_owned());
            done += len;
        }
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (i, etag) in etags.iter().enumerate() {
            xml.push_str(&format!("<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>", i + 1, etag.replace('&', "&amp;")));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let len = xml.len() as u64;
        self.oss_send(target, Method::POST, &format!("?uploadId={upload_id}"), reqwest::Body::from(xml), len, ctx).await?;
        Ok(())
    }

    async fn oss_send(&self, target: &OssTarget, method: Method, sub: &str, body: reqwest::Body, len: u64, ctx: &UploadCtx) -> Result<reqwest::Response> {
        let url = format!("{}{sub}", object_url(target)?);
        // 分片是文件内容，初始化和合并是 XML；签名串里的 Content-Type 要和请求头一致
        let content_type = if method == Method::PUT { "application/octet-stream" } else { "application/xml" };
        let date = chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let mut builder = self
            .http
            .request(method.clone(), url)
            .header(header::AUTHORIZATION, oss_auth(target, method.as_str(), content_type, &date, sub))
            .header(header::DATE, &date)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, len)
            .timeout(PART_TIMEOUT)
            .body(body);
        if !target.sts.is_empty() {
            builder = builder.header("x-oss-security-token", &target.sts);
        }
        let response = tokio::select! {
            response = builder.send() => response?,
            () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
        };
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let code = xml_tag(&text, "Code").unwrap_or_default();
            return Err(AppError::Api(format!("光鸭云盘上传失败（OSS HTTP {status} {code}）")));
        }
        Ok(response)
    }
}

#[async_trait]
impl Drive for GuangYa {
    async fn quota(&self) -> Result<Quota> {
        // 容量查不到不影响其他功能
        let Ok(data) = self.call("/assets/v1/get_assets", &json!({}), "查询容量").await else {
            return Ok(Quota::default());
        };
        let total = data.get("totalSpaceSize").and_then(as_u64).unwrap_or_default();
        let used = data.get("usedSpaceSize").and_then(as_u64).unwrap_or_default();
        Ok(Quota { used, total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        self.list_dir(fid).await
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let name = check_name(name)?;
        let body = json!({ "parentId": api_id(parent_fid), "dirName": name, "failIfNameExist": true });
        let data = self.call("/userres/v1/file/create_dir", &body, "新建文件夹").await?;
        let fid = first_str(&data, &["fileId", "id"]);
        if fid.is_empty() {
            return Err(AppError::Api("光鸭云盘没有返回新文件夹的 ID".into()));
        }
        Ok(DriveFile { fid, name: name.to_owned(), is_dir: true, size: None, time: Some(now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let body = json!({ "fileId": fid, "newName": check_name(name)? });
        let data = self.call("/userres/v1/file/rename", &body, "重命名").await?;
        self.wait_task(&data, "重命名").await
    }

    async fn delete(&self, fids: &[String]) -> Result<()> {
        let data = self.call("/userres/v1/file/delete_file", &json!({ "fileIds": fids }), "删除").await?;
        self.wait_task(&data, "删除").await
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let data = self.call("/userres/v1/get_res_download_url", &json!({ "fileId": fid }), "获取下载地址").await?;
        into_link(&data)
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        let name = check_name(name)?;
        if let Some(fid) = self.find_dir(parent_fid, name).await? {
            return Ok(fid);
        }
        Ok(self.create_folder(parent_fid, name).await?.fid)
    }

    /// 用整文件 MD5 建任务（156 即秒传）→ 用 STS 临时凭据直传 OSS → 等服务端校验出 fileId
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let name = check_name(name)?;
        let size = tokio::fs::metadata(src).await?.len();
        let md5 = md5_file(src, &ctx).await?;
        let body = json!({
            "capacity": 2,
            "name": name,
            "parentId": api_id(parent_fid),
            "res": { "fileSize": size, "md5": md5 },
        });
        let response = self.post("/nd.bizuserres.s/v1/get_res_center_token", &body, true).await?;
        (ctx.checkpoint)(None);
        let instant = code_of(&response) == "156";
        let data = if instant { data_of(&response) } else { check(response, "上传")? };
        let task_id = first_str(&data, &["taskId"]);
        if task_id.is_empty() {
            return Err(AppError::Api("光鸭云盘没有创建上传任务".into()));
        }
        if !instant {
            let target = oss_target(&data)?;
            (ctx.progress)(UploadProgress::Uploading(0));
            self.oss_upload(&target, src, size, &ctx).await?;
        }
        (ctx.progress)(UploadProgress::Uploading(size));
        for _ in 0..UPLOAD_MAX_POLLS {
            let body = json!({ "taskId": task_id });
            let status = self.post("/nd.bizuserres.s/v1/file/get_info_by_task_id", &body, true).await?;
            if !first_str(&data_of(&status), &["fileId"]).is_empty() {
                return Ok(());
            }
            let code = code_of(&status);
            if !code.is_empty() && code != "0" && !UPLOAD_PENDING.contains(&code.as_str()) {
                check(status, "上传")?;
            }
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(AppError::Api("光鸭云盘还在校验上传的文件，请稍后刷新查看".into()))
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        if fids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        let code = options.password.as_deref().unwrap_or_default().trim().to_owned();
        let body = json!({
            "fileIds": fids,
            "title": "AllPan 分享",
            // 0 表示永久
            "validateDuration": options.expire_days.unwrap_or(0),
            "shareType": if code.is_empty() { 0 } else { 1 },
            "code": code,
            "autoFillCode": false,
            "trafficLimit": "0",
            "maxRestoreCount": 0,
            "downloadType": 1,
        });
        let data = self.call("/userres/v1/share_file", &body, "创建分享").await?;
        let share_id = first_str(&data, &["shareId", "id"]);
        let mut url = first_str(&data, &["shareUrl"]);
        if url.is_empty() {
            if share_id.is_empty() {
                return Err(AppError::Api("光鸭云盘没有返回分享链接".into()));
            }
            url = format!("{SITE}/s/{share_id}");
        }
        // data 缺失时会退回顶层，顶层的 code 是业务码 "0"
        let returned = first_str(&data, &["code"]);
        let password = Some(returned).filter(|c| !c.is_empty() && c != "0").or(Some(code).filter(|c| !c.is_empty()));
        let expires_at = options.expire_days.map(|days| {
            (chrono::Local::now() + chrono::Duration::days(i64::from(days))).format(TIME_FORMAT).to_string()
        });
        Ok(ShareLink { url, password, expires_at, warning: None })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        let body = json!({ "fileIds": fids, "parentId": api_id(target_fid) });
        let data = self.call("/userres/v1/file/move_file", &body, "移动").await?;
        self.wait_task(&data, "移动").await
    }

    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("光鸭云盘复制"))
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("光鸭云盘回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("光鸭云盘回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("光鸭云盘回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("光鸭云盘回收站"))
    }

    async fn open_share(&self, share_id: &str, code: Option<&str>) -> Result<OpenedShare> {
        let body = json!({ "shareId": share_id, "code": code.unwrap_or_default().trim() });
        let data = check(self.post("/userres/v1/get_share_access_token", &body, false).await?, "打开分享")?;
        let access = first_str(&data, &["accessToken", "access_token"]);
        if access.is_empty() {
            return Err(AppError::Api("分享链接无效".into()));
        }
        // 标题拿不到时用分享 ID 代替
        let title = match self.post("/userres/v1/get_share_summary", &json!({ "shareId": share_id }), false).await {
            Ok(v) if is_ok(&v) => first_str(&data_of(&v), &["title", "shareName"]),
            _ => String::new(),
        };
        let session = ShareSession { share_id: share_id.to_owned(), access };
        Ok(OpenedShare {
            title: if title.is_empty() { share_id.to_owned() } else { title },
            session: serde_json::to_string(&session)?,
            root: ROOT.to_owned(),
        })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        let parent = api_id(share_file_id(dir));
        let mut files = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pager = super::Pager::with_max(MAX_PAGES);
        loop {
            let mut body = json!({
                "parentId": parent,
                "pageSize": PAGE_SIZE,
                "orderBy": 0,
                "sortType": 0,
                "accessToken": s.access,
            });
            // 游标在网页端是数值偏移，是数字就按数字发
            if let Some(c) = &cursor {
                body["cursor"] = c.parse::<u64>().map_or_else(|_| json!(c), |n| json!(n));
            }
            let data = check(self.post("/userres/v1/get_share_page_files_list", &body, false).await?, "读取分享")?;
            let items = list_items(&data);
            files.extend(items.iter().filter_map(to_file).map(share_entry));
            let next = Some(first_str(&data, &["cursor"])).filter(|c| !c.is_empty());
            // 有 hasMore 听它的；没有就按 total 和游标偏移比较；都没有才看本页是否满
            let more = if let Some(more) = data.get("hasMore").and_then(Value::as_bool) {
                more
            } else if let Some(total) = data.get("total").and_then(as_u64) {
                let offset = next.as_deref().and_then(|c| c.parse().ok()).unwrap_or(files.len() as u64);
                total > 0 && offset < total
            } else {
                items.len() as u64 >= PAGE_SIZE && next.is_some()
            };
            match next {
                Some(next) if more => {
                    pager.advance(&next)?;
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(files)
    }

    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        self.restore_share(&s, fids, target_fid).await
    }

    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let (file_id, name) = fid.split_once(':').ok_or_else(|| AppError::Invalid(format!("无效的文件标识：{fid}")))?;
        let body = json!({ "fileId": file_id, "accessToken": s.access });
        let response = self.post("/userres/v1/get_share_download_url", &body, false).await?;
        // 207：分享者没开免登录下载，要转存到自己网盘再取链
        if code_of(&response) != "207" {
            let link = into_link(&check(response, "获取下载地址")?)?;
            return Ok(ShareDownload { link, cleanup: None });
        }
        let temp = self.ensure_folder(ROOT, TEMP_DIR).await?;
        let find = |files: Vec<DriveFile>| files.into_iter().find(|f| !f.is_dir && f.name == name);
        // 之前转存过、还没清理的副本直接复用
        let copy = match find(self.list_dir(&temp).await?) {
            Some(copy) => copy,
            None => {
                self.restore_share(&s, &[fid.to_owned()], &temp).await?;
                find(self.list_dir(&temp).await?)
                    .ok_or_else(|| AppError::Api("转存后没有在临时目录里找到文件".into()))?
            }
        };
        let link = self.download_link(&copy.fid).await?;
        Ok(ShareDownload { link, cleanup: Some(copy.fid) })
    }
}

// ---------- 账号接口 ----------

async fn account_post(
    http: &reqwest::Client,
    device: &Device,
    path: &str,
    body: &Value,
    extra: &[(&str, &str)],
) -> Result<Value> {
    let enc = |s: &str| utf8_percent_encode(s, SEGMENT).to_string();
    // 只带 User-Agent 时风控严格的线路会直接 403，Origin / Referer / Accept-Language 都要带
    let mut builder = http
        .post(format!("{ACCOUNT}{path}"))
        .header("X-Client-Id", CLIENT_ID)
        .header("X-Client-Version", "0.0.1")
        .header("X-Device-Id", enc(&device.id))
        .header("X-Device-Model", "chrome%2F131.0.0.0")
        .header("X-Device-Name", "PC-Chrome")
        .header("X-Device-Sign", enc(&device.sign))
        .header("X-Os-Version", "Win32")
        .header("X-Platform-Version", "1")
        .header("X-Protocol-Version", "301")
        .header("X-Sdk-Version", "9.1.3")
        .header(header::ACCEPT, "application/json, text/plain, */*")
        .header(header::ORIGIN, SITE)
        .header(header::REFERER, format!("{SITE}/"))
        .header(header::ACCEPT_LANGUAGE, "zh-CN")
        .header(header::USER_AGENT, UA)
        .json(body);
    for (key, value) in extra {
        builder = builder.header(*key, *value);
    }
    let response = builder.send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes).map_err(|_| AppError::Api(format!("光鸭云盘账号接口请求失败（HTTP {status}）")))
}

/// 返回 (captcha_token, 是否要求网页人机验证)
async fn init_captcha(http: &reqwest::Client, device: &Device, action: &str, meta: &Value) -> Result<(String, bool)> {
    let body = json!({ "client_id": CLIENT_ID, "action": action, "device_id": device.id, "captcha_token": "", "meta": meta });
    let v = account_post(http, device, "/v1/shield/captcha/init", &body, &[]).await?;
    Ok((first_str(&v, &["captcha_token"]), !first_str(&v, &["url"]).is_empty()))
}

fn captcha_rejected(v: &Value) -> bool {
    ["code", "error"].iter().any(|k| matches!(first_str(v, &[*k]).as_str(), "captcha_required" | "captcha_invalid"))
}

async fn sign_in(http: &reqwest::Client, device: &Device, account: &str, phrase: &str) -> Result<Tokens> {
    let username = normalize_account(account);
    let meta = account_meta(&username);
    // 人机验证令牌被拒时重新初始化，最多试三次
    for _ in 0..3 {
        let (captcha, _) = init_captcha(http, device, "POST:/v1/auth/signin", &meta).await?;
        let mut body = json!({ "client_id": CLIENT_ID, "username": username });
        body[SECRET_FIELD] = json!(phrase);
        let extra: Vec<(&str, &str)> = if captcha.is_empty() { Vec::new() } else { vec![("X-Captcha-Token", captcha.as_str())] };
        let v = account_post(http, device, "/v1/auth/signin", &body, &extra).await?;
        if captcha_rejected(&v) {
            continue;
        }
        if !is_ok(&v) {
            return Err(account_error(&v, "光鸭云盘登录失败"));
        }
        return tokens_of(&v);
    }
    Err(AppError::Api("人机验证没有通过，请改用验证码登录或稍后再试".into()))
}

async fn refresh_tokens(http: &reqwest::Client, device: &Device, refresh: &str) -> Result<Tokens> {
    let body = json!({ "client_id": CLIENT_ID, "grant_type": "refresh_token", "refresh_token": refresh });
    let v = account_post(http, device, "/v1/auth/token", &body, &[("X-Action", "401")]).await?;
    if !is_ok(&v) {
        return Err(AppError::Auth("光鸭云盘登录已过期，请删除后重新添加".into()));
    }
    tokens_of(&v)
}

fn tokens_of(v: &Value) -> Result<Tokens> {
    let data = data_of(v);
    let access = first_str(&data, &["access_token", "accessToken"]);
    if access.is_empty() {
        return Err(AppError::Api("光鸭云盘没有返回登录令牌".into()));
    }
    Ok(Tokens {
        access,
        refresh: first_str(&data, &["refresh_token", "refreshToken"]),
        expires_in: data.get("expires_in").and_then(as_u64).unwrap_or(0).min(31_536_000),
    })
}

fn account_error(v: &Value, fallback: &str) -> AppError {
    let code = Some(first_str(v, &["code"])).filter(|c| !c.is_empty()).unwrap_or_else(|| first_str(v, &["error"]));
    let msg = first_str(v, &["msg", "message", "error_description"]);
    match code.as_str() {
        "too_many_requests" => AppError::Api("登录太频繁，请稍后再试".into()),
        "invalid_account_or_password" | "invalid_credentials" | "unauthenticated" | "user_not_found" => {
            AppError::Invalid("账号或密码错误".into())
        }
        "verification_required" | "verification_code_required" => {
            AppError::SmsRequired("光鸭云盘要求这次登录做短信验证".into())
        }
        c if c.starts_with("invalid_pass") => AppError::Invalid("账号或密码错误".into()),
        c if c.starts_with("pass") && (c.ends_with("_required") || c.ends_with("_not_set")) => {
            AppError::Invalid("这个账号还没设置密码，请改用验证码登录".into())
        }
        c if c.contains("captcha") || msg.contains("captcha") => {
            AppError::Api("人机验证没有通过，请改用验证码登录或稍后再试".into())
        }
        _ if !msg.is_empty() => AppError::Api(format!("光鸭云盘：{msg}")),
        _ => AppError::Api(fallback.to_owned()),
    }
}

/// 11 位手机号要写成 "+86 xxx"
fn normalize_account(raw: &str) -> String {
    let s = raw.trim();
    let digits: String = s.chars().filter(char::is_ascii_digit).collect();
    if s.starts_with("+86") {
        format!("+86 {}", digits.strip_prefix("86").unwrap_or(&digits))
    } else if s.len() == 11 && s.chars().all(|c| c.is_ascii_digit()) {
        format!("+86 {s}")
    } else {
        s.to_owned()
    }
}

fn account_meta(account: &str) -> Value {
    if account.starts_with('+') {
        json!({ "phone_number": account })
    } else if account.contains('@') {
        json!({ "email": account })
    } else {
        json!({ "username": account })
    }
}

/// 发短信验证码；会话由前端原样传回 [`verify_sms`]
pub async fn send_sms(http: &reqwest::Client, mobile: &str) -> Result<SmsSession> {
    let device = Device::random();
    let phone = normalize_account(mobile);
    if !phone.starts_with("+86 ") {
        return Err(AppError::Invalid("请填写 11 位手机号".into()));
    }
    let meta = json!({ "phone_number": phone });
    for _ in 0..3 {
        let (captcha, web) = init_captcha(http, &device, "POST:/v1/auth/verification", &meta).await?;
        if web {
            return Err(AppError::Api("光鸭云盘要求网页人机验证，暂时无法在这里发送验证码，请改用密码登录".into()));
        }
        let body = json!({ "client_id": CLIENT_ID, "phone_number": phone, "target": "ANY" });
        // 即使是空串也要带这个头，服务端按它是否存在判断
        let v = account_post(http, &device, "/v1/auth/verification", &body, &[("X-Captcha-Token", captcha.as_str())]).await?;
        if captcha_rejected(&v) {
            continue;
        }
        if !is_ok(&v) {
            return Err(account_error(&v, "发送验证码失败"));
        }
        let data = data_of(&v);
        let verification_id = first_str(&data, &["verification_id"]);
        if verification_id.is_empty() {
            return Err(AppError::Api("验证码发送太频繁，请稍后再试".into()));
        }
        let is_user = data.get("is_user").and_then(Value::as_bool).unwrap_or(true);
        return Ok(SmsSession { device_id: device.id, device_sign: device.sign, phone, verification_id, is_user });
    }
    Err(AppError::Api("人机验证没有通过，请稍后再试".into()))
}

/// 校验验证码并登录，返回要保存的凭据（refresh token + 设备标识）
pub async fn verify_sms(http: &reqwest::Client, state: &Value, code: &str) -> Result<Credentials> {
    let s: SmsSession =
        serde_json::from_value(state.clone()).map_err(|_| AppError::Invalid("验证码会话无效，请重新发送验证码".into()))?;
    let code = code.trim();
    if !(4..=8).contains(&code.len()) || !code.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::Invalid("验证码应为 4 到 8 位数字".into()));
    }
    // 没注册的手机号这里不代为注册
    if !s.is_user {
        return Err(AppError::Invalid("这个手机号还没有注册光鸭云盘，请先到官网注册".into()));
    }
    let device = Device { id: s.device_id.clone(), sign: s.device_sign.clone() };
    let body = json!({ "client_id": CLIENT_ID, "verification_id": s.verification_id, "verification_code": code });
    let v = account_post(http, &device, "/v1/auth/verification/verify", &body, &[]).await?;
    if !is_ok(&v) {
        return Err(account_error(&v, "验证码不正确"));
    }
    let verification_token = first_str(&data_of(&v), &["verification_token"]);
    if verification_token.is_empty() {
        return Err(AppError::Invalid("验证码不正确".into()));
    }
    let body = json!({
        "client_id": CLIENT_ID,
        "username": s.phone,
        "verification_code": code,
        "verification_token": verification_token,
    });
    let v = account_post(http, &device, "/v1/auth/signin", &body, &[]).await?;
    if !is_ok(&v) {
        return Err(account_error(&v, "光鸭云盘登录失败"));
    }
    let tokens = tokens_of(&v)?;
    if tokens.refresh.is_empty() {
        return Err(AppError::Api("光鸭云盘没有返回 refresh token".into()));
    }
    Ok(Credentials::from([
        ("refreshToken".to_owned(), tokens.refresh),
        ("deviceId".to_owned(), s.device_id),
        ("deviceSign".to_owned(), s.device_sign),
    ]))
}

// ---------- 响应解析 ----------

fn code_of(v: &Value) -> String {
    first_str(v, &["code"])
}

fn is_ok(v: &Value) -> bool {
    if v.get("success").and_then(Value::as_bool) == Some(false) || !first_str(v, &["error"]).is_empty() {
        return false;
    }
    let code = code_of(v);
    code.is_empty() || code == "0"
}

/// 业务数据一般在 data 里，少数接口直接放在顶层
fn data_of(v: &Value) -> Value {
    match v.get("data") {
        Some(data @ Value::Object(_)) => data.clone(),
        _ => v.clone(),
    }
}

fn check(v: Value, action: &str) -> Result<Value> {
    if is_ok(&v) {
        return Ok(data_of(&v));
    }
    let code = code_of(&v);
    let msg = first_str(&v, &["msg", "message", "error_description"]);
    Err(match code.as_str() {
        "209" => AppError::Invalid("提取码不正确".into()),
        "200" | "201" | "202" => AppError::Api("分享已失效或被取消".into()),
        "205" | "206" | "207" | "504" => AppError::Api("分享者限制了下载".into()),
        "157" => AppError::Api("光鸭云盘空间不足".into()),
        // 网页端通道对非会员限制了单文件下载大小，是服务端规则，换网页端的请求头绕不过去
        "254" => AppError::Api("光鸭云盘限制非会员通过网页端下载大文件，这个文件需要开通会员后才能下载或预览".into()),
        // 网页端的人机验证过期，重新获取一次通常就好
        "9" => AppError::Api("光鸭云盘页面验证已过期，请重试".into()),
        "103" => AppError::Api("光鸭云盘服务响应超时，请重试".into()),
        _ if !msg.is_empty() => AppError::Api(format!("光鸭云盘{action}失败：{msg}")),
        _ => AppError::Api(format!("光鸭云盘{action}失败（{code}）")),
    })
}

/// 依次取第一个非空字段；数字也转成字符串，字面量 "null" 视为空
fn first_str(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| match v.get(*key)? {
            Value::String(s) if !s.is_empty() && s != "null" => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

/// 数字字段有时是字符串
fn as_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn as_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// 不同接口的列表字段名不统一
fn list_items(data: &Value) -> Vec<Value> {
    ["list", "items", "files", "records", "content"]
        .iter()
        .find_map(|key| data.get(*key)?.as_array().cloned())
        .unwrap_or_default()
}

fn to_file(item: &Value) -> Option<DriveFile> {
    let fid = first_str(item, &["fileId", "file_id", "id", "resId", "resourceId"]);
    let name = first_str(item, &["fileName", "name", "filename", "dirName", "title"]);
    if fid.is_empty() || name.is_empty() {
        return None;
    }
    let flag = |key: &str| item.get(key).and_then(Value::as_bool).unwrap_or(false);
    let is_dir = match first_str(item, &["resType"]).as_str() {
        "2" => true,
        "1" => false,
        _ => {
            let kind = first_str(item, &["type", "fileType"]).to_ascii_lowercase();
            flag("isDir") || flag("isFolder") || flag("dir") || matches!(kind.as_str(), "folder" | "dir" | "directory")
        }
    };
    let size = if is_dir { None } else { item.get("fileSize").or_else(|| item.get("size")).and_then(as_u64) };
    let time = ["updatedAt", "updateTime", "utime", "mtime", "createdAt", "createTime", "ctime"]
        .iter()
        .find_map(|key| parse_time(item.get(*key)?));
    Some(DriveFile { fid, name, is_dir, size, time })
}

/// 时间可能是秒或毫秒时间戳、RFC 3339，或 "YYYY-MM-DD HH:MM:SS"
fn parse_time(value: &Value) -> Option<String> {
    if let Some(n) = as_i64(value).filter(|n| *n > 0) {
        return format_unix(if n > 1_000_000_000_000 { n / 1000 } else { n });
    }
    let text = value.as_str()?.trim();
    format_time(text).or_else(|| {
        let time = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
        Some(time.format(TIME_FORMAT).to_string())
    })
}

/// 分享里的文件 fid 带上文件名，转存到临时目录后要靠名字找回
fn share_entry(mut file: DriveFile) -> DriveFile {
    if !file.is_dir {
        file.fid = format!("{}:{}", file.fid, file.name);
    }
    file
}

fn share_file_id(fid: &str) -> &str {
    fid.split_once(':').map_or(fid, |(id, _)| id)
}

/// 根目录在接口里是空串
fn api_id(fid: &str) -> &str {
    if fid == ROOT { "" } else { fid }
}

fn check_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(AppError::Invalid("名称不能为空，也不能包含 / 或 \\".into()));
    }
    Ok(name)
}

fn into_link(data: &Value) -> Result<DownloadLink> {
    let url = first_str(data, &["signedURL", "signedUrl", "downloadUrl", "download_url", "url", "cdnUrl"]);
    if url.is_empty() {
        return Err(AppError::Api("没有拿到下载地址".into()));
    }
    public_url(&url)?;
    Ok(DownloadLink {
        url,
        size: data.get("size").and_then(as_u64),
        // 直链校验网页端 UA 和官网 Referer
        headers: vec![("User-Agent", UA.to_owned()), ("Referer", format!("{SITE}/"))],
    })
}

// ---------- OSS ----------

/// 凭据可能平铺在 data，也可能裹在 creds 里
fn oss_target(data: &Value) -> Result<OssTarget> {
    let creds = data.get("creds").cloned().unwrap_or(Value::Null);
    let field = |keys: &[&str]| Some(first_str(data, keys)).filter(|v| !v.is_empty()).unwrap_or_else(|| first_str(&creds, keys));
    let target = OssTarget {
        endpoint: field(&["fullEndPoint", "endPoint"]),
        bucket: field(&["bucketName"]),
        key: field(&["objectPath"]).trim_start_matches('/').to_owned(),
        ak: field(&["accessKeyID", "accessKeyId"]),
        sk: field(&["secretAccessKey"]),
        sts: field(&["sessionToken"]),
    };
    let required = [&target.endpoint, &target.bucket, &target.key, &target.ak, &target.sk];
    if required.iter().any(|s| s.is_empty()) {
        return Err(AppError::Api("光鸭云盘返回的上传凭据不完整".into()));
    }
    Ok(target)
}

/// 虚拟主机风格：{bucket}.{endpoint 主机}/{按段转义的对象键}
fn object_url(target: &OssTarget) -> Result<String> {
    let endpoint = target.endpoint.trim();
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("https", endpoint));
    let host = rest.split('/').next().unwrap_or_default();
    let prefix = format!("{}.", target.bucket);
    let host = if host.starts_with(&prefix) { host.to_owned() } else { format!("{prefix}{host}") };
    let path: Vec<String> = target.key.split('/').map(|s| utf8_percent_encode(s, SEGMENT).to_string()).collect();
    let url = format!("{scheme}://{host}/{}", path.join("/"));
    public_url(&url)?;
    Ok(url)
}

/// OSS V1 签名：HMAC-SHA1(VERB \n \n Content-Type \n Date \n x-oss-* 头 + /bucket/key?子资源)
fn oss_auth(target: &OssTarget, method: &str, content_type: &str, date: &str, sub: &str) -> String {
    let mut text = format!("{method}\n\n{content_type}\n{date}\n");
    if !target.sts.is_empty() {
        text.push_str(&format!("x-oss-security-token:{}\n", target.sts));
    }
    text.push_str(&format!("/{}/{}{sub}", target.bucket, target.key));
    let mut mac = Hmac::<Sha1>::new_from_slice(target.sk.as_bytes()).expect("HMAC 接受任意长度的密钥");
    mac.update(text.as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    format!("OSS {}:{signature}", target.ak)
}

fn xml_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(text[start..end].trim().to_owned()).filter(|s| !s.is_empty())
}

// ---------- 其他 ----------

fn random_hex32() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 每个请求重新生成
fn traceparent() -> String {
    format!("00-{}-{}-01", random_hex32(), &random_hex32()[..16])
}

async fn md5_file(src: &Path, ctx: &UploadCtx) -> Result<String> {
    let mut file = tokio::fs::File::open(src).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut read_total = 0u64;
    (ctx.progress)(UploadProgress::Hashing(0));
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read_total += n as u64;
        (ctx.progress)(UploadProgress::Hashing(read_total));
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts() {
        assert_eq!(normalize_account(" 13800138000 "), "+86 13800138000");
        assert_eq!(normalize_account("+86 138 0013 8000"), "+86 13800138000");
        assert_eq!(normalize_account("a@b.com"), "a@b.com");
        assert_eq!(account_meta("+86 13800138000"), json!({ "phone_number": "+86 13800138000" }));
        let device = Device::random();
        assert_eq!(device.id.len(), 32);
        assert!(device.sign.starts_with(&format!("wdi10.{}", device.id)));
    }

    #[test]
    fn responses() {
        assert!(is_ok(&json!({ "code": 0, "data": {} })));
        assert!(!is_ok(&json!({ "code": "209" })));
        assert!(!is_ok(&json!({ "error": "unauthenticated" })));
        assert!(matches!(check(json!({ "code": "209" }), "x"), Err(AppError::Invalid(_))));
        assert_eq!(check(json!({ "code": 0, "data": { "a": 1 } }), "x").unwrap(), json!({ "a": 1 }));
        assert_eq!(first_str(&json!({ "a": "null", "b": 7 }), &["a", "b"]), "7");
        assert!(captcha_rejected(&json!({ "error": "captcha_required" })));
    }

    #[test]
    fn files() {
        let dir = to_file(&json!({ "fileId": "d1", "fileName": "照片", "resType": 2 })).unwrap();
        assert!(dir.is_dir);
        assert_eq!(dir.size, None);
        let file = to_file(&json!({ "id": "f1", "name": "a.txt", "fileSize": "12", "updatedAt": 1_700_000_000 })).unwrap();
        assert!(!file.is_dir);
        assert_eq!(file.size, Some(12));
        assert!(file.time.is_some());
        assert_eq!(share_entry(file).fid, "f1:a.txt");
        assert_eq!(share_file_id("f1:a:b.txt"), "f1");
        assert_eq!(share_file_id("d1"), "d1");
        assert_eq!(api_id(ROOT), "");
        assert_eq!(list_items(&json!({ "records": [1, 2] })).len(), 2);
    }

    #[test]
    fn oss() {
        let target = OssTarget {
            endpoint: "https://oss-cn-hangzhou.aliyuncs.com".into(),
            bucket: "bkt".into(),
            key: "dir/中 文.txt".into(),
            ak: "ak".into(),
            sk: "sk".into(),
            sts: "tok".into(),
        };
        assert_eq!(object_url(&target).unwrap(), "https://bkt.oss-cn-hangzhou.aliyuncs.com/dir/%E4%B8%AD%20%E6%96%87.txt");
        let auth = oss_auth(&target, "PUT", "application/octet-stream", "Mon, 01 Jan 2024 00:00:00 GMT", "?partNumber=1&uploadId=u");
        assert!(auth.starts_with("OSS ak:"));
        assert_eq!(auth, oss_auth(&target, "PUT", "application/octet-stream", "Mon, 01 Jan 2024 00:00:00 GMT", "?partNumber=1&uploadId=u"));
        assert_eq!(xml_tag("<a><UploadId> x1 </UploadId></a>", "UploadId").as_deref(), Some("x1"));
        assert_eq!(xml_tag("<a/>", "UploadId"), None);
    }
}
