//! Dropbox（REST API v2）。
//!
//! OAuth 浏览器授权拿到 refresh token（见 oauth_login；本机无代理时连不上
//! Dropbox 域，需系统代理——reqwest 默认读 Windows 系统代理）。
//! Dropbox 的 fid 就是路径（fid "/" 为根目录，path="" 表示根）；
//! 管理接口在 api.dropboxapi.com（RPC，JSON 体），
//! 内容接口在 content.dropboxapi.com（下载直传 / 上传会话，参数放 Dropbox-API-Arg 头）。
//! 删除 = 移入 Dropbox 回收站；个人版回收站没有公开 API，回收站能力不支持。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

use super::{ensure_folder_by_list, format_time, Drive, DriveFile, DownloadLink, Quota, ShareLink, ShareOptions, UploadCtx, UploadProgress};

const API: &str = "https://api.dropboxapi.com/2";
const CONTENT: &str = "https://content.dropboxapi.com/2";
const OAUTH_TOKEN: &str = "https://api.dropboxapi.com/oauth2/token";
/// 内置 rclone 公共应用凭据；凭据里带了 clientId/clientSecret 时以凭据为准
const DEFAULT_CLIENT_ID: &str = "5jcck7diasz0rqy";
const DEFAULT_CLIENT_SECRET: &str = "1n9m04y2zx7bf26";
/// 上传分片 8 MiB（官方建议值；会话无总量上限，单请求 ≤150MiB 不适用本流程）
const CHUNK_SIZE: u64 = 8 * 1024 * 1024;
/// 提前 5 分钟刷新
const TOKEN_MARGIN: Duration = Duration::from_secs(300);

pub struct Dropbox {
    net: crate::net_proxy::SwitchingClient,
    account_id: String,
    credentials: Credentials,
    client_id: String,
    client_secret: String,
    refresh_token: Mutex<String>,
    access: Mutex<(String, Instant)>,
    refreshing: tokio::sync::Mutex<()>,
}

impl Dropbox {
    pub async fn login(_http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        // 专用客户端：Dropbox 网关对共享客户端的 h2/默认 TLS 栈组合会返回
        // HTTP 500（pan123/天翼同款网关兼容模式），固定 HTTP/1.1 并实时跟随代理
        let refresh = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("缺少 Dropbox 的刷新令牌，请重新登录".into()))?;
        let drive = Self {
            net: crate::net_proxy::SwitchingClient::with_http1(true)?,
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
            eprintln!("[allpan] Dropbox 令牌保存失败，重启后可能需要重新登录：{e}");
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
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
            ])
            .send()
            .await?;
        let status = response.status();
        let value: Value = serde_json::from_slice(&response.bytes().await?).map_err(|e| {
            AppError::Auth(format!("Dropbox 刷新登录态失败：响应无法解析（HTTP {}，{e}）", status.as_u16()))
        })?;
        if let Some(error) = value.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Err(AppError::Auth(format!("Dropbox 登录态已失效（{error}）：请删除账号后重新登录")));
        }
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("Dropbox 刷新登录态失败：没有返回 access token".into()))?
            .to_owned();
        let expires_in = value.get("expires_in").and_then(Value::as_i64).unwrap_or(14400).max(120) as u64;
        // Dropbox 的 refresh token 长期有效不轮换；返回了才更新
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

    /// RPC 调用（api.dropboxapi.com/2/...，JSON 体）；401 强制刷新重试一次
    async fn rpc<F, Fut>(&self, step: &str, build: F) -> Result<Value>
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

    /// rpc 的带请求体记录版本
    async fn rpc_with_body<F, Fut>(&self, step: &str, request_body: &Value, build: F) -> Result<Value>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        let token = self.ensure_access().await?;
        let response = build(token).await?;
        if response.status().as_u16() == 401 {
            let token = self.force_refresh().await?;
            let response = build(token).await?;
            return self.read_json_with_body(response, step, Some(request_body)).await;
        }
        self.read_json_with_body(response, step, Some(request_body)).await
    }

    /// Dropbox 错误形态是 error_summary（409 等业务冲突也走这里）
    async fn read_json(&self, response: reqwest::Response, step: &str) -> Result<Value> {
        self.read_json_with_body(response, step, None).await
    }

    /// 带请求体记录的版本：500/协议错误时把发出的 JSON 打进日志方便对照
    async fn read_json_with_body(
        &self,
        response: reqwest::Response,
        step: &str,
        request_body: Option<&Value>,
    ) -> Result<Value> {
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]);
            if let Some(body) = request_body {
                eprintln!(
                    "[allpan] Dropbox {step} 请求体：{}",
                    serde_json::to_string(body).unwrap_or_default()
                );
            }
            eprintln!("[allpan] Dropbox {step} 的响应无法解析（HTTP {}）：{head}", status.as_u16());
            AppError::Api(format!("Dropbox {step}失败：返回了无法识别的内容（HTTP {}）", status.as_u16()))
        })?;
        if let Some(summary) = value.get("error_summary").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Err(AppError::Api(format!("Dropbox {step}失败：{summary}")));
        }
        Ok(value)
    }

    /// Dropbox API 的路径：根目录用空串（""），其余原样传。
    /// 前端的根 fid 是 "root"/"/"——"root" 会被 Dropbox 当成字面文件夹名而 500
    fn api_path(fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "/" || fid == "root" {
            String::new()
        } else {
            fid.trim_end_matches('/').to_owned()
        }
    }

    /// 拼子路径：父路径走 api_path 归一（根目录直接 "/name"）
    fn join(parent_fid: &str, name: &str) -> String {
        let parent = Self::api_path(parent_fid);
        format!("{parent}/{name}")
    }

    fn entry_to_file(entry: &Value) -> Option<DriveFile> {
        let tag = entry.get(".tag").and_then(Value::as_str)?;
        let name = entry.get("name").and_then(Value::as_str)?;
        Some(DriveFile {
            fid: entry.get("path_display").and_then(Value::as_str).unwrap_or_default().to_owned(),
            name: name.to_owned(),
            is_dir: tag == "folder",
            size: entry.get("size").and_then(Value::as_u64).filter(|n| *n > 0),
            time: entry.get("client_modified").and_then(Value::as_str).and_then(format_time),
        })
    }
}

#[async_trait]
impl Drive for Dropbox {
    async fn quota(&self) -> Result<Quota> {
        let value = self
            .rpc("读取容量", |token| {
                self.net.client()
                    .post(format!("{API}/users/get_space_usage"))
                    .bearer_auth(token)
                    .send()
            })
            .await?;
        let used = value.get("used").and_then(Value::as_u64).unwrap_or(0);
        // allocation 的 tag 区分 individual/team，总量字段同名
        let total = value
            .pointer("/allocation/allocated")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(Quota { used, total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let path = Self::api_path(fid);
        let mut out = Vec::new();
        let request_body = json!({ "path": path, "limit": 500 });
        let first = self
            .rpc_with_body("读取列表", &request_body, |token| {
                self.net.client()
                    .post(format!("{API}/files/list_folder"))
                    .bearer_auth(token)
                    .json(&request_body)
                    .send()
            })
            .await?;
        let mut current = first;
        loop {
            if let Some(entries) = current.get("entries").and_then(Value::as_array) {
                out.extend(entries.iter().filter_map(Self::entry_to_file));
            }
            if !current.get("has_more").and_then(Value::as_bool).unwrap_or(false) {
                return Ok(out);
            }
            let cursor = current
                .get("cursor")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::Api("Dropbox 列表分页缺 cursor".into()))?
                .to_owned();
            current = self
                .rpc("读取列表分页", |token| {
                    self.net.client()
                        .post(format!("{API}/files/list_folder/continue"))
                        .bearer_auth(token)
                        .json(&json!({ "cursor": cursor }))
                        .send()
                })
                .await?;
        }
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let path = Self::join(parent_fid, name);
        let value = self
            .rpc("新建文件夹", |token| {
                self.net.client()
                    .post(format!("{API}/files/create_folder_v2"))
                    .bearer_auth(token)
                    .json(&json!({ "path": path, "autorename": true }))
                    .send()
            })
            .await?;
        value.pointer("/metadata").and_then(Self::entry_to_file).ok_or_else(|| AppError::Api("Dropbox 新建文件夹成功但没有返回目录信息".into()))
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let api = Self::api_path(fid);
        let parent = api.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let to = if parent.is_empty() { format!("/{name}") } else { format!("{parent}/{name}") };
        // autorename: 目标同名时服务端自动改名，避免 409 冲突
        self.rpc("重命名", |token| {
            self.net.client()
                .post(format!("{API}/files/move_v2"))
                .bearer_auth(token)
                .json(&json!({ "from_path": fid, "to_path": to, "autorename": true }))
                .send()
        })
        .await?;
        Ok(())
    }

    /// DELETE 移入 Dropbox 回收站
    async fn delete(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            self.rpc("删除", |token| {
                self.net.client()
                    .post(format!("{API}/files/delete_v2"))
                    .bearer_auth(token)
                    .json(&json!({ "path": fid }))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    /// 临时直链（无需 Bearer，4 小时有效）；每次下载现取，地址会过期
    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let value = self
            .rpc("获取下载地址", |token| {
                self.net.client()
                    .post(format!("{API}/files/get_temporary_link"))
                    .bearer_auth(token)
                    .json(&json!({ "path": fid }))
                    .send()
            })
            .await?;
        let url = value
            .get("link")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Dropbox 没有返回下载地址".into()))?
            .to_owned();
        let size = value.pointer("/metadata/size").and_then(Value::as_u64);
        Ok(DownloadLink { url, size, headers: Vec::new() })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        ensure_folder_by_list(self, parent_fid, name).await
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        let path = Self::join(parent_fid, name);
        // 空文件走单请求 upload（会话流表达不了 0 字节区间）
        if size == 0 {
            let token = self.ensure_access().await?;
            let arg = json!({ "path": path, "mode": "add", "autorename": true, "mute": false });
            let response = self.net.client()
                    .post(format!("{CONTENT}/files/upload"))
                .bearer_auth(token)
                .header("Dropbox-API-Arg", arg.to_string())
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(Vec::new())
                .send()
                .await?;
            self.read_json(response, "完成上传").await?;
            (ctx.progress)(UploadProgress::Uploading(0));
            return Ok(());
        }
        // 可恢复会话：start → append_v2 → finish；官方单请求上限 150MiB，会话流无此限制
        let token = self.ensure_access().await?;
        let start = self.net.client()
                        .post(format!("{CONTENT}/files/upload_session/start"))
            .bearer_auth(token)
            .header("Dropbox-API-Arg", json!({ "close": false }).to_string())
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(Vec::new())
            .send()
            .await?;
        let session = self.read_json(start, "发起上传").await?;
        let session_id = session
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Dropbox 上传会话没有返回会话标识".into()))?
            .to_owned();

        let mut file = tokio::fs::File::open(src).await?;
        let mut uploaded: u64 = 0;
        let mut chunk = vec![0u8; CHUNK_SIZE as usize];
        use tokio::io::AsyncReadExt;
        loop {
            if ctx.cancel.is_cancelled() {
                // 取消时结束会话，服务端丢弃半成品
                let token = self.ensure_access().await?;
                let _ = self.net.client()
                            .post(format!("{CONTENT}/files/upload_session/finish"))
                    .bearer_auth(token)
                    .header("Dropbox-API-Arg", json!({
                        "cursor": { "session_id": session_id, "offset": uploaded },
                        "commit": { "path": path, "mode": "add", "autorename": true }
                    }).to_string())
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(Vec::new())
                    .send()
                    .await;
                return Err(AppError::Invalid("上传已取消".into()));
            }
            let n = file.read(&mut chunk).await?;
            let last = n == 0;
            let arg = if last {
                json!({
                    "cursor": { "session_id": session_id, "offset": uploaded },
                    "commit": { "path": path, "mode": "add", "autorename": true, "mute": false }
                })
            } else {
                json!({ "cursor": { "session_id": session_id, "offset": uploaded }, "close": false })
            };
            let token = self.ensure_access().await?;
            let mut response = self.net.client()
                    .post(if last {
                    format!("{CONTENT}/files/upload_session/finish")
                } else {
                    format!("{CONTENT}/files/upload_session/append_v2")
                })
                .bearer_auth(token)
                .header("Dropbox-API-Arg", arg.to_string())
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(chunk[..n].to_vec())
                .send()
                .await?;
            let status = response.status();
            // 429/5xx 退避重试一次（Dropbox 限流常规表现）
            if status.as_u16() == 429 || status.as_u16() >= 500 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let token = self.ensure_access().await?;
                response = self.net.client()
                            .post(if last {
                        format!("{CONTENT}/files/upload_session/finish")
                    } else {
                        format!("{CONTENT}/files/upload_session/append_v2")
                    })
                    .bearer_auth(token)
                    .header("Dropbox-API-Arg", arg.to_string())
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(chunk[..n].to_vec())
                    .send()
                    .await?;
            }
            if last {
                self.read_json(response, "完成上传").await?;
                (ctx.progress)(UploadProgress::Uploading(size));
                return Ok(());
            }
            self.read_json(response, "上传分片").await?;
            uploaded += n as u64;
            (ctx.progress)(UploadProgress::Uploading(uploaded));
        }
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        let Some(fid) = fids.first() else {
            return Err(AppError::Invalid("没有选择要分享的文件".into()));
        };
        if fids.len() > 1 {
            return Err(AppError::Unsupported("Dropbox 一次分享多个文件"));
        }
        if options.password.is_some() {
            return Err(AppError::Unsupported("Dropbox 分享的提取码"));
        }
        let result = self
            .rpc("创建分享", |token| {
                self.net.client()
                    .post(format!("{API}/sharing/create_shared_link_with_settings"))
                    .bearer_auth(token)
                    .json(&json!({
                        "path": fid,
                        "settings": { "requested_visibility": { ".tag": "public" } }
                    }))
                    .send()
            })
            .await;
        // 已存在同路径分享时，链接要从 list_shared_links 里拿
        let url = match result {
            Ok(value) => value.pointer("/url").and_then(Value::as_str).map(str::to_owned),
            Err(AppError::Api(message)) if message.contains("shared_link_already_exists") => {
                let value = self
                    .rpc("查询分享", |token| {
                        self.net.client()
                            .post(format!("{API}/sharing/list_shared_links"))
                            .bearer_auth(token)
                            .json(&json!({ "path": fid, "direct_only": true }))
                            .send()
                    })
                    .await?;
                value
                    .pointer("/links/0/url")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }
            Err(e) => return Err(e),
        };
        let Some(url) = url.filter(|s| !s.is_empty()) else {
            return Err(AppError::Api("Dropbox 没有返回分享链接".into()));
        };
        Ok(ShareLink { url, password: None, expires_at: None, warning: Some("Dropbox 分享不支持有效期与提取码".into()) })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            let name = Self::api_path(fid).rsplit('/').next().unwrap_or_default().to_owned();
            let to = Self::join(target_fid, &name);
            self.rpc("移动", |token| {
                self.net.client()
                    .post(format!("{API}/files/move_v2"))
                    .bearer_auth(token)
                    .json(&json!({ "from_path": fid, "to_path": to, "autorename": true }))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            let name = Self::api_path(fid).rsplit('/').next().unwrap_or_default().to_owned();
            let to = Self::join(target_fid, &name);
            self.rpc("复制", |token| {
                self.net.client()
                    .post(format!("{API}/files/copy_v2"))
                    .bearer_auth(token)
                    .json(&json!({ "from_path": fid, "to_path": to, "autorename": true }))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("Dropbox 回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("Dropbox 回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("Dropbox 回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("Dropbox 回收站"))
    }

    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let value = self
            .rpc("搜索", |token| {
                self.net.client()
                    .post(format!("{API}/files/search_v2"))
                    .bearer_auth(token)
                    .json(&json!({
                        "query": keyword,
                        "options": { "path": "", "max_results": 50, "order_by": "relevance" },
                        "match_field_options": { "include_highlights": false }
                    }))
                    .send()
            })
            .await?;
        let mut out = Vec::new();
        if let Some(matches) = value.get("matches").and_then(Value::as_array) {
            for m in matches {
                // search_v2 的元数据嵌套两层：matches[].metadata.metadata
                if let Some(file) = m.pointer("/metadata/metadata").and_then(Self::entry_to_file) {
                    out.push(file);
                }
                if out.len() >= super::SEARCH_LIMIT {
                    break;
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_path_normalizes_root_markers() {
        // 前端根 fid 有 "root"/"/" 两种形态；Dropbox API 的根路径是空串，
        // 传字面 "root" 会被当成名为 root 的文件夹（实测 HTTP 500）
        assert_eq!(Dropbox::api_path("root"), "");
        assert_eq!(Dropbox::api_path("/"), "");
        assert_eq!(Dropbox::api_path(""), "");
        assert_eq!(Dropbox::api_path("/文档"), "/文档");
        assert_eq!(Dropbox::api_path("/Docs/file.txt"), "/Docs/file.txt");
    }

    #[test]
    fn join_builds_paths() {
        assert_eq!(Dropbox::join("root", "a.txt"), "/a.txt");
        assert_eq!(Dropbox::join("/", "a.txt"), "/a.txt");
        assert_eq!(Dropbox::join("/Docs", "a.txt"), "/Docs/a.txt");
    }
}
