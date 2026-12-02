//! Google Drive（Drive API v3）。
//!
//! OAuth 登录拿到 refresh token（见 oauth_login），连接时换 access token。
//! fid 是 Google 的文件 id，根目录固定 "root"；删除 = 移入 Google 回收站
//! （再 DELETE 一次已进回收站的文件 = 彻底删除，delete_temp 用它清理临时副本）。
//! Google 允许同名文件并存，上传不做改名。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

use super::{
    ensure_folder_by_list, format_time, Drive, DriveFile, DownloadLink, Quota, ShareLink, ShareOptions, UploadCtx,
    UploadProgress,
};

const DRIVE_API: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3";
const OAUTH_TOKEN: &str = "https://oauth2.googleapis.com/token";
/// 内置公共应用凭据（rclone 与 AlistGo 共用）；凭据里带了就优先用凭据的
const DEFAULT_CLIENT_ID: &str = "202264815644.apps.googleusercontent.com";
const DEFAULT_CLIENT_SECRET: &str = "X4Z3ca8xfWDb1Voo-F9a7ZxJ";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// 上传分片 8 MiB（Google 要求 256KiB 的倍数，除最后一片）
const CHUNK_SIZE: u64 = 8 * 1024 * 1024;
/// 提前 5 分钟刷新
const TOKEN_MARGIN: Duration = Duration::from_secs(300);

pub struct GoogleDrive {
    net: crate::net_proxy::SwitchingClient,
    account_id: String,
    credentials: Credentials,
    client_id: String,
    client_secret: String,
    refresh_token: Mutex<String>,
    access: Mutex<(String, Instant)>,
    refreshing: tokio::sync::Mutex<()>,
}

impl GoogleDrive {
    pub async fn login(_http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        let refresh = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("缺少 Google Drive 的刷新令牌，请重新登录".into()))?;
        let drive = Self {
            net: crate::net_proxy::SwitchingClient::new()?, 
            account_id,
            credentials: credentials.clone(),
            client_id: credentials
                .get("clientId")
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_CLIENT_ID)
                .to_owned(),
            client_secret: credentials
                .get("clientSecret")
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_CLIENT_SECRET)
                .to_owned(),
            refresh_token: Mutex::new(refresh.to_owned()),
            access: Mutex::new((String::new(), Instant::now())),
            refreshing: tokio::sync::Mutex::default(),
        };
        drive.ensure_access().await?;
        Ok(drive)
    }

    async fn save_credentials(&self) {
        let mut credentials = self.credentials.clone();
        credentials.insert("refreshToken".to_owned(), self.refresh_token.lock().expect("rt lock").clone());
        credentials.insert("clientId".to_owned(), self.client_id.clone());
        credentials.insert("clientSecret".to_owned(), self.client_secret.clone());
        if let Err(e) = secrets::save(&self.account_id, &credentials) {
            eprintln!("[allpan] Google Drive 令牌保存失败，重启后可能需要重新登录：{e}");
        }
    }

    async fn ensure_access(&self) -> Result<String> {
        {
            let (token, expiry) = &*self.access.lock().expect("access lock");
            if !token.is_empty() && *expiry > Instant::now() + TOKEN_MARGIN {
                return Ok(token.clone());
            }
        }
        let _guard = self.refreshing.lock().await;
        {
            let (token, expiry) = &*self.access.lock().expect("access lock");
            if !token.is_empty() && *expiry > Instant::now() + TOKEN_MARGIN {
                return Ok(token.clone());
            }
        }
        let refresh = self.refresh_token.lock().expect("rt lock").clone();
        let response = self.net.client()
                        .post(OAUTH_TOKEN)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
            ])
            .send()
            .await?;
        let status = response.status();
        let value: Value = serde_json::from_slice(&response.bytes().await?).map_err(|e| {
            AppError::Auth(format!("Google Drive 刷新登录态失败：响应无法解析（HTTP {}，{e}）", status.as_u16()))
        })?;
        if let Some(error) = value.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Err(AppError::Auth(format!(
                "Google Drive 登录态已失效（{error}）：请删除账号后重新登录"
            )));
        }
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("Google Drive 刷新登录态失败：没有返回 access token".into()))?
            .to_owned();
        let expires_in = value.get("expires_in").and_then(Value::as_i64).unwrap_or(3600).max(120) as u64;
        // Google 的 refresh token 长期有效不轮换；返回了才更新
        if let Some(rotated) = value.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            *self.refresh_token.lock().expect("rt lock") = rotated.to_owned();
            self.save_credentials().await;
        }
        *self.access.lock().expect("access lock") = (access.clone(), Instant::now() + Duration::from_secs(expires_in));
        Ok(access)
    }

    async fn force_refresh(&self) -> Result<String> {
        // 这里绝不能再抢 refreshing 锁：ensure_access 内部也要拿同一把，
        // 先抢再调它就是自重入死锁（一次 401 挂死整个账号）。清空 access 后
        // 由 ensure_access 走正常刷新路径，单飞语义由它内部的锁保证。
        *self.access.lock().expect("access lock") = (String::new(), Instant::now());
        self.ensure_access().await
    }

    /// 带 Bearer 的 API 请求；401 时强制刷新重试一次
    async fn api<F, Fut>(&self, step: &str, build: F) -> Result<Value>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        let token = self.ensure_access().await?;
        let response = build(token).await?;
        if response.status().as_u16() == 401 {
            let token = self.force_refresh().await?;
            let response = build(token).await?;
            return self.read_json(response, step).await;
        }
        self.read_json(response, step).await
    }

    async fn read_json(&self, response: reqwest::Response, step: &str) -> Result<Value> {
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]);
            eprintln!("[allpan] Google Drive {step} 的响应无法解析（HTTP {}）：{head}", status.as_u16());
            AppError::Api(format!("Google Drive {step}失败：返回了无法识别的内容（HTTP {}）", status.as_u16()))
        })?;
        if let Some(message) = value.pointer("/error/message").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Err(AppError::Api(format!("Google Drive {step}失败：{message}")));
        }
        Ok(value)
    }

    fn file_to_entry(file: &Value) -> Option<DriveFile> {
        let fid = file.get("id").and_then(Value::as_str)?;
        let name = file.get("name").and_then(Value::as_str)?;
        Some(DriveFile {
            fid: fid.to_owned(),
            name: name.to_owned(),
            is_dir: file.get("mimeType").and_then(Value::as_str) == Some(FOLDER_MIME),
            size: file.get("size").and_then(Value::as_u64).filter(|n| *n > 0),
            time: file.get("modifiedTime").and_then(Value::as_str).and_then(format_time),
        })
    }

    async fn list_query(&self, query: &str, order: &str, step: &str) -> Result<Vec<DriveFile>> {
        let mut out = Vec::new();
        let mut page_token = String::new();
        for _ in 0..super::MAX_LIST_PAGES {
            let mut url = format!(
                "{DRIVE_API}/files?q={query}&pageSize=200&orderBy={order}\
                 &fields=nextPageToken,files(id,name,mimeType,size,modifiedTime)&supportsAllDrives=false"
            );
            if !page_token.is_empty() {
                url.push_str(&format!("&pageToken={page_token}"));
            }
            let value = self.api(step, |token| self.net.client().get(&url).bearer_auth(token).send()).await?;
            if let Some(files) = value.get("files").and_then(Value::as_array) {
                out.extend(files.iter().filter_map(Self::file_to_entry));
            }
            let Some(next) = value.get("nextPageToken").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return Ok(out);
            };
            page_token = next.to_owned();
        }
        Err(AppError::Api("Google Drive 翻页超出上限，请减少单层文件数量".into()))
    }
}

/// DELETE 默认移入回收站；已进回收站的文件再 DELETE 一次 = 彻底删除
/// （delete_temp 用它清理临时副本，不让回收站被临时副本塞满）
impl GoogleDrive {
    async fn delete_one(&self, fid: &str) -> Result<()> {
        let token = self.ensure_access().await?;
        let response = self.net.client()
                        .delete(format!("{DRIVE_API}/files/{fid}?supportsAllDrives=false"))
            .bearer_auth(token)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            return Err(AppError::Api(format!("Google Drive 删除失败：{message}")));
        }
        Ok(())
    }
}

#[async_trait]
impl Drive for GoogleDrive {
    async fn quota(&self) -> Result<Quota> {
        let value = self
            .api("读取容量", |token| {
                self.net.client()
                    .get(format!("{DRIVE_API}/about?fields=storageQuota"))
                    .bearer_auth(token)
                    .send()
            })
            .await?;
        let quota = value.get("storageQuota").cloned().unwrap_or(Value::Null);
        let used = quota.get("usage").and_then(Value::as_u64).unwrap_or(0);
        let total = quota.get("limit").and_then(Value::as_u64).unwrap_or(0);
        Ok(Quota { used, total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let fid = if fid.is_empty() { "root" } else { fid };
        // q 里的 fid 是 Google 的 id / "root"，不含需要编码的字符
        self.list_query(&format!("'{fid}' in parents and trashed=false"), "folder,name", "读取列表").await
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let value = self
            .api("新建文件夹", |token| {
                self.net.client()
                    .post(format!("{DRIVE_API}/files?fields=id,name,mimeType"))
                    .bearer_auth(token)
                    .json(&json!({ "name": name, "mimeType": FOLDER_MIME, "parents": [parent_fid] }))
                    .send()
            })
            .await?;
        Self::file_to_entry(&value).ok_or_else(|| AppError::Api("Google Drive 新建文件夹成功但没有返回目录信息".into()))
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        self.api("重命名", |token| {
            self.net.client()
                .patch(format!("{DRIVE_API}/files/{fid}?fields=id"))
                .bearer_auth(token)
                .json(&json!({ "name": name }))
                .send()
        })
        .await?;
        Ok(())
    }

    /// Google 的 DELETE 默认移入回收站；delete_one 的第二次调用才彻底删除
    async fn delete(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            self.delete_one(fid).await?;
        }
        Ok(())
    }

    /// 上传的临时副本直接彻底删除，不塞回收站
    async fn delete_temp(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            // 第一次 DELETE 移入回收站，第二次删除回收站里的同 id = 彻底清除
            if self.delete_one(fid).await.is_ok() {
                let _ = self.delete_one(fid).await;
            }
        }
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let token = self.ensure_access().await?;
        let value = self
            .api("读取文件信息", |token| {
                self.net.client()
                    .get(format!("{DRIVE_API}/files/{fid}?fields=id,name,size,mimeType"))
                    .bearer_auth(token)
                    .send()
            })
            .await?;
        let url = format!("{DRIVE_API}/files/{fid}?alt=media&acknowledgeAbuse=true");
        Ok(DownloadLink {
            url,
            size: value.get("size").and_then(Value::as_u64),
            // Google 的下载域不吃免认证直链，下载器要带着 access token 去
            headers: vec![("Authorization", format!("Bearer {token}"))],
        })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        ensure_folder_by_list(self, parent_fid, name).await
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        // 可恢复上传：POST 拿会话地址，再分片 PUT（Google 用 308 表示继续）
        let token = self.ensure_access().await?;
        let response = self.net.client()
                        .post(format!("{DRIVE_UPLOAD}/files?uploadType=resumable&fields=id"))
            .bearer_auth(token)
            .header("X-Upload-Content-Length", size.to_string())
            .json(&json!({ "name": name, "parents": [parent_fid], "mimeType": "application/octet-stream" }))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let value = self.read_json(response, "发起上传").await?;
            let _ = value;
            return Err(AppError::Api("Google Drive 发起上传失败".into()));
        }
        let session_url = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Google Drive 上传会话没有返回会话地址".into()))?
            .to_owned();

        let mut file = tokio::fs::File::open(src).await?;
        let mut uploaded: u64 = 0;
        if size == 0 {
            let response = self.net.client()
                    .put(&session_url)
                .header("Content-Range", "bytes */0")
                .body(Vec::new())
                .send()
                .await?;
            self.read_json(response, "完成上传").await?;
            (ctx.progress)(UploadProgress::Uploading(0));
            return Ok(());
        }
        let mut chunk = vec![0u8; CHUNK_SIZE as usize];
        use tokio::io::AsyncReadExt;
        loop {
            if ctx.cancel.is_cancelled() {
                let _ = self.net.client().delete(&session_url).send().await;
                return Err(AppError::Invalid("上传已取消".into()));
            }
            let n = file.read(&mut chunk).await.map_err(AppError::Io)?;
            if n == 0 {
                break;
            }
            let end = uploaded + n as u64 - 1;
            let range = if end + 1 == size {
                format!("bytes {uploaded}-{end}/{size}")
            } else {
                format!("bytes {uploaded}-{end}/*")
            };
            let mut response = self.net.client()
                    .put(&session_url)
                .header("Content-Range", range.clone())
                .body(chunk[..n].to_vec())
                .send()
                .await?;
            // 5xx/429 退避后重试一次（Google 限流的常规表现）
            let status = response.status();
            if status.as_u16() >= 500 || status.as_u16() == 429 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                response = self.net.client()
                            .put(&session_url)
                    .header("Content-Range", range)
                    .body(chunk[..n].to_vec())
                    .send()
                    .await?;
            }
            let status = response.status();
            // 308 = 分片已收，继续；2xx = 整个上传完成
            if status.as_u16() == 308 {
                uploaded += n as u64;
                (ctx.progress)(UploadProgress::Uploading(uploaded));
                continue;
            }
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                let message = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
                return Err(AppError::Api(format!("Google Drive 上传分片失败：{message}")));
            }
            let value = response.json::<Value>().await.unwrap_or(Value::Null);
            let _ = value;
            (ctx.progress)(UploadProgress::Uploading(size));
            return Ok(());
        }
        // 文件被并发截断成 0 字节之类：会话没收尾，补一个空收尾
        let response = self.net.client()
                        .put(&session_url)
            .header("Content-Range", format!("bytes */{size}"))
            .body(Vec::new())
            .send()
            .await?;
        self.read_json(response, "完成上传").await?;
        Ok(())
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        let Some(fid) = fids.first() else {
            return Err(AppError::Invalid("没有选择要分享的文件".into()));
        };
        if fids.len() > 1 {
            return Err(AppError::Unsupported("Google Drive 一次分享多个文件"));
        }
        if options.password.is_some() {
            return Err(AppError::Unsupported("Google Drive 分享的提取码"));
        }
        let value = self
            .api("创建分享", |token| {
                self.net.client()
                    .post(format!("{DRIVE_API}/files/{fid}/permissions?fields=id"))
                    .bearer_auth(token)
                    .json(&json!({ "role": "reader", "type": "anyone" }))
                    .send()
            })
            .await?;
        let _ = value;
        let info = self
            .api("读取文件信息", |token| {
                self.net.client()
                    .get(format!("{DRIVE_API}/files/{fid}?fields=id,mimeType"))
                    .bearer_auth(token)
                    .send()
            })
            .await?;
        let url = if info.get("mimeType").and_then(Value::as_str) == Some(FOLDER_MIME) {
            format!("https://drive.google.com/drive/folders/{fid}")
        } else {
            format!("https://drive.google.com/file/d/{fid}/view")
        };
        Ok(ShareLink { url, password: None, expires_at: None, warning: Some("Google Drive 分享不支持有效期与提取码".into()) })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            let current = self
                .api("读取文件信息", |token| {
                    self.net.client()
                        .get(format!("{DRIVE_API}/files/{fid}?fields=parents"))
                        .bearer_auth(token)
                        .send()
                })
                .await?;
            let parents = current
                .get("parents")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")
                })
                .unwrap_or_default();
            let remove = if parents.is_empty() { String::new() } else { format!("&removeParents={parents}") };
            self.api("移动", |token| {
                self.net.client()
                    .patch(format!("{DRIVE_API}/files/{fid}?addParents={target_fid}{remove}&fields=id"))
                    .bearer_auth(token)
                    .json(&json!({}))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            self.api("复制", |token| {
                self.net.client()
                    .post(format!("{DRIVE_API}/files/{fid}/copy?fields=id"))
                    .bearer_auth(token)
                    .json(&json!({ "parents": [target_fid] }))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        // trashedTime 当删除时间；文件在回收站里 name/size 都还在
        let mut out = Vec::new();
        let mut page_token = String::new();
        for _ in 0..super::MAX_LIST_PAGES {
            let mut url = format!(
                "{DRIVE_API}/files?q=trashed%3Dtrue&pageSize=200\
                 &fields=nextPageToken,files(id,name,mimeType,size,trashedTime)"
            );
            if !page_token.is_empty() {
                url.push_str(&format!("&pageToken={page_token}"));
            }
            let value = self.api("读取回收站", |token| self.net.client().get(&url).bearer_auth(token).send()).await?;
            if let Some(files) = value.get("files").and_then(Value::as_array) {
                for file in files {
                    let Some(mut entry) = Self::file_to_entry(file) else { continue };
                    entry.time = file.get("trashedTime").and_then(Value::as_str).and_then(format_time);
                    out.push(entry);
                }
            }
            let Some(next) = value.get("nextPageToken").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return Ok(out);
            };
            page_token = next.to_owned();
        }
        Err(AppError::Api("Google Drive 回收站翻页超出上限".into()))
    }

    async fn restore(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            self.api("恢复", |token| {
                self.net.client()
                    .patch(format!("{DRIVE_API}/files/{fid}?fields=id"))
                    .bearer_auth(token)
                    .json(&json!({ "trashed": false }))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        // 回收站里的文件 DELETE 即彻底删除
        self.delete(fids).await
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("Google Drive 清空回收站"))
    }

    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let keyword = keyword.replace('\'', "\\'");
        let out = self
            .list_query(&format!("name contains '{keyword}' and trashed=false"), "folder,name", "搜索")
            .await?;
        Ok(out.into_iter().take(super::SEARCH_LIMIT).collect())
    }
}
