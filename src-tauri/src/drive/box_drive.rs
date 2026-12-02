//! Box（REST API v2.0）。
//!
//! OAuth 浏览器授权拿到 refresh token（见 oauth_login；本机无代理时连不上
//! Box 域，需系统代理——reqwest 默认读 Windows 系统代理）。注意 Box 的
//! refresh token 是单次轮换制：每次刷新后必须立刻写回凭据，旧令牌立即作废。
//! fid 是 Box 的 item id（根目录固定 "0"）；文件与文件夹是两套端点。
//! 删除 = 移入 Box 回收站（可恢复）；彻底删除走 trash 端点（delete_temp 用）。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use sha1::{Digest, Sha1};
use serde_json::{json, Value};

use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

use super::{
    ensure_folder_by_list, format_time, Drive, DriveFile, DownloadLink, Quota, ShareLink, ShareOptions, UploadCtx,
    UploadProgress,
};

const API: &str = "https://api.box.com/2.0";
const UPLOAD: &str = "https://upload.box.com/api/2.0";
const OAUTH_TOKEN: &str = "https://api.box.com/oauth2/token";
/// 内置 rclone 公共应用凭据；凭据里带了 clientId/clientSecret 时以凭据为准
const DEFAULT_CLIENT_ID: &str = "d0374ba6pgmaguie02ge15sv1mllndho";
const DEFAULT_CLIENT_SECRET: &str = "grWXGU7zW6034GI54GuswaDQdE30QOfn";
/// 上传分片 8 MiB（官方会话分片 8~32MiB 的下限档）
const CHUNK_SIZE: u64 = 8 * 1024 * 1024;
/// 提前 5 分钟刷新
const TOKEN_MARGIN: Duration = Duration::from_secs(300);

pub struct BoxDrive {
    net: crate::net_proxy::SwitchingClient,
    account_id: String,
    credentials: Credentials,
    client_id: String,
    client_secret: String,
    /// Box 的 refresh token 一次性轮换：刷新后旧令牌立即作废，
    /// 并发请求绝不能拿同一个旧令牌刷两次
    refresh_token: Mutex<String>,
    access: Mutex<(String, Instant)>,
    refreshing: tokio::sync::Mutex<()>,
}

impl BoxDrive {
    pub async fn login(_http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        let refresh = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("缺少 Box 的刷新令牌，请重新登录".into()))?;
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
            eprintln!("[allpan] Box 令牌保存失败，重启后可能需要重新登录：{e}");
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
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
            ])
            .send()
            .await?;
        let status = response.status();
        let value: Value = serde_json::from_slice(&response.bytes().await?).map_err(|e| {
            AppError::Auth(format!("Box 刷新登录态失败：响应无法解析（HTTP {}，{e}）", status.as_u16()))
        })?;
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                let error = value.get("error").and_then(Value::as_str).unwrap_or("未知错误");
                AppError::Auth(format!("Box 登录态已失效（{error}）：请删除账号后重新登录"))
            })?
            .to_owned();
        // 轮换制：新 refresh token 立刻落盘，旧令牌随即作废
        let rotated = value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("Box 刷新登录态失败：没有返回新的刷新令牌".into()))?
            .to_owned();
        *self.refresh_token.lock().expect("rt lock") = rotated;
        self.save_credentials().await;
        let expires_in = value.get("expires_in").and_then(Value::as_i64).unwrap_or(3600).max(120) as u64;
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

    async fn read_json(&self, response: reqwest::Response, step: &str) -> Result<Value> {
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]);
            eprintln!("[allpan] Box {step} 的响应无法解析（HTTP {}）：{head}", status.as_u16());
            AppError::Api(format!("Box {step}失败：返回了无法识别的内容（HTTP {}）", status.as_u16()))
        })?;
        if let Some(message) = value
            .pointer("/message") // Box 业务错误形如 {type:"error", status, code, message}
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let code = value.get("code").and_then(Value::as_str).unwrap_or_default();
            return Err(AppError::Api(format!("Box {step}失败：{message}（{code}）")));
        }
        Ok(value)
    }

    /// 带 Bearer 的 API 请求；401 强制刷新重试一次（RequestBuilder 不能复用，闭包式）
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

    /// Box 的 item 都是 {type:"file"|"folder", id, name, ...}，统一转 DriveFile
    fn item_to_file(item: &Value) -> Option<DriveFile> {
        let fid = item.get("id").and_then(Value::as_str)?;
        let name = item.get("name").and_then(Value::as_str)?;
        Some(DriveFile {
            fid: fid.to_owned(),
            name: name.to_owned(),
            is_dir: item.get("type").and_then(Value::as_str) == Some("folder"),
            size: item.get("size").and_then(Value::as_u64).filter(|n| *n > 0),
            time: item.get("modified_at").and_then(Value::as_str).and_then(format_time),
        })
    }
}

/// fid 拼进 URL path 前百分号编码：fid 含 / ? # 等字符时会改写请求路径。
/// Box 的 item id 都是纯数字，编码对正常值零影响
fn enc_fid(fid: &str) -> String {
    percent_encoding::utf8_percent_encode(fid, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// 文件与文件夹是两套端点：先按 files 试，404 再按 folders
impl BoxDrive {
    async fn patch_item(&self, fid: &str, body: Value, step: &str) -> Result<Value> {
        let fid = &enc_fid(fid);
        let files = {
            let token = self.ensure_access().await?;
            let response = self.net.client()
                    .put(format!("{API}/files/{fid}"))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await?;
            let status = response.status();
            if status.as_u16() == 404 {
                None
            } else {
                Some(self.read_json(response, step).await?)
            }
        };
        if let Some(value) = files {
            return Ok(value);
        }
        self.api(step, |token| {
            self.net.client()
                .put(format!("{API}/folders/{fid}"))
                .bearer_auth(token)
                .json(&body)
                .send()
        })
        .await
    }
}

#[async_trait]
impl Drive for BoxDrive {
    async fn quota(&self) -> Result<Quota> {
        let value = self
            .api("读取容量", |token| {
                self.net.client().get(format!("{API}/users/me?fields=space_used,space_total")).bearer_auth(token).send()
            })
            .await?;
        Ok(Quota {
            used: value.get("space_used").and_then(Value::as_u64).unwrap_or(0),
            total: value.get("space_total").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let fid = if fid.is_empty() { "0" } else { fid };
        let fid = &enc_fid(fid);
        let mut out = Vec::new();
        let mut offset = 0u64;
        // Box 是 offset 分页；一次最多 1000 条
        loop {
            let value = self
                .api("读取列表", |token| {
                    self.net.client()
                        .get(format!("{API}/folders/{fid}/items"))
                        .query(&[
                            ("fields", &"type,id,name,size,modified_at"),
                            ("limit", &"1000"),
                            ("offset", &offset.to_string().as_str()),
                        ])
                        .bearer_auth(token)
                        .send()
                })
                .await?;
            if let Some(entries) = value.get("entries").and_then(Value::as_array) {
                out.extend(entries.iter().filter_map(Self::item_to_file));
            }
            let total = value.get("total_count").and_then(Value::as_u64).unwrap_or(0);
            offset += 1000;
            if offset >= total {
                return Ok(out);
            }
            if offset > 200_000 {
                return Err(AppError::Api("Box 目录翻页超出上限，请减少单层文件数量".into()));
            }
        }
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let value = self
            .api("新建文件夹", |token| {
                self.net.client()
                    .post(format!("{API}/folders"))
                    .bearer_auth(token)
                    .json(&json!({ "name": name, "parent": { "id": parent_fid } }))
                    .send()
            })
            .await?;
        Self::item_to_file(&value).ok_or_else(|| AppError::Api("Box 新建文件夹成功但没有返回目录信息".into()))
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        self.patch_item(fid, json!({ "name": name }), "重命名").await?;
        Ok(())
    }

    /// DELETE 移入 Box 回收站（可恢复）
    async fn delete(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            let fid = &enc_fid(fid);
            let token = self.ensure_access().await?;
            let files = {
                let response = self.net.client()
                            .delete(format!("{API}/files/{fid}"))
                    .bearer_auth(token)
                    .send()
                    .await?;
                let status = response.status();
                if status.as_u16() == 404 {
                    None
                } else {
                    Some((status, response))
                }
            };
            match files {
                Some((status, _)) if !status.is_success() && status.as_u16() != 204 => {
                    return Err(AppError::Api(format!("Box 删除失败（HTTP {}）", status.as_u16())));
                }
                Some(_) => {}
                None => {
                    // files 端点 404 → 是文件夹
                    let token = self.ensure_access().await?;
                    let response = self.net.client()
                                    .delete(format!("{API}/folders/{fid}"))
                        .bearer_auth(token)
                        .send()
                        .await?;
                    let status = response.status();
                    if !status.is_success() && status.as_u16() != 204 {
                        return Err(AppError::Api(format!("Box 删除失败（HTTP {}）", status.as_u16())));
                    }
                }
            }
        }
        Ok(())
    }

    /// 上传的临时副本直接从回收站彻底清除，不塞回收站
    async fn delete_temp(&self, fids: &[String]) -> Result<()> {
        self.delete(fids).await?;
        for fid in fids {
            let fid = &enc_fid(fid);
            let token = self.ensure_access().await?;
            // files 回收站彻底删除；失败（多半是文件夹）则试 folders 的 trash 端点
            let _ = self.net.client().delete(format!("{API}/files/{fid}/trash")).bearer_auth(token).send().await;
        }
        Ok(())
    }

    /// 下载 = 内容端点 302 到免鉴权 CDN 直链，用 Location 当下载地址
    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let fid = &enc_fid(fid);
        let token = self.ensure_access().await?;
        let value = self
            .api("读取文件信息", |token| {
                self.net.client()
                    .get(format!("{API}/files/{fid}?fields=size,name"))
                    .bearer_auth(token)
                    .send()
            })
            .await?;
        let size = value.get("size").and_then(Value::as_u64);
        let response = self.net.client()
                        .get(format!("{API}/files/{fid}/content"))
            .bearer_auth(token)
            .send()
            .await?;
        let url = match response.headers().get(reqwest::header::LOCATION) {
            Some(loc) => loc.to_str().unwrap_or_default().to_owned(),
            None => return Err(AppError::Api("Box 没有返回下载直链".into())),
        };
        if url.is_empty() {
            return Err(AppError::Api("Box 没有返回下载直链".into()));
        }
        Ok(DownloadLink { url, size, headers: Vec::new() })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        ensure_folder_by_list(self, parent_fid, name).await
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        // 空文件走单请求 multipart（会话流程不收 0 字节分片）
        if size == 0 {
            let token = self.ensure_access().await?;
            let attributes = json!({ "name": name, "parent": { "id": parent_fid } });
            let form = reqwest::multipart::Form::new()
                .text("attributes", attributes.to_string())
                .part("file", reqwest::multipart::Part::bytes(Vec::new()).file_name(name.to_owned()));
            let response = self.net.client()
                    .post(format!("{UPLOAD}/files/content"))
                .bearer_auth(token)
                .multipart(form)
                .send()
                .await?;
            self.read_json(response, "完成上传").await?;
            (ctx.progress)(UploadProgress::Uploading(0));
            return Ok(());
        }
        // 大文件走会话：create → 分片 PUT（带分片 SHA1）→ commit（带整文件 SHA1 摘要头）
        let value = self
            .api("发起上传", |token| {
                self.net.client()
                    .post(format!("{UPLOAD}/files/upload_sessions"))
                    .bearer_auth(token)
                    .json(&json!({ "file_size": size, "file_name": name, "parent": { "id": parent_fid } }))
                    .send()
            })
            .await?;
        let session_id = value.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Box 上传会话没有返回会话标识".into()))?
            .to_owned();
        let part_size = value.get("part_size").and_then(Value::as_u64).unwrap_or(CHUNK_SIZE).max(1);
        let part_upload_url = value
            .pointer("/session_endpoints/upload_part_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Box 上传会话没有返回分片地址".into()))?
            .to_owned();
        let commit_url = value
            .pointer("/session_endpoints/commit_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Box 上传会话没有返回提交地址".into()))?
            .to_owned();

        let mut file = tokio::fs::File::open(src).await?;
        let mut uploaded: u64 = 0;
        let mut parts: Vec<Value> = Vec::new();
        let mut whole = Sha1::new();
        let mut buf = vec![0u8; part_size as usize];
        use tokio::io::AsyncReadExt;
        loop {
            if ctx.cancel.is_cancelled() {
                let token = self.ensure_access().await?;
                let _ = self.net.client()
                            .delete(format!("{UPLOAD}/files/upload_sessions/{session_id}"))
                    .bearer_auth(token)
                    .send()
                    .await;
                return Err(AppError::Invalid("上传已取消".into()));
            }
            let n = file.read(&mut buf).await?;
            if n == 0 && !parts.is_empty() {
                break;
            }
            let part_sha = Sha1::digest(&buf[..n]);
            let token = self.ensure_access().await?;
            let mut response = self.net.client()
                    .put(&part_upload_url)
                .bearer_auth(token)
                .header("Content-Range", format!("bytes {}-{}/{}", uploaded, uploaded + n as u64 - 1, size))
                .header("Digest", format!("SHA1={}", base64::engine::general_purpose::STANDARD.encode(part_sha)))
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(buf[..n].to_vec())
                .send()
                .await?;
            let status = response.status();
            if status.as_u16() == 429 || status.as_u16() >= 500 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let token = self.ensure_access().await?;
                response = self.net.client()
                            .put(&part_upload_url)
                    .bearer_auth(token)
                    .header("Content-Range", format!("bytes {}-{}/{}", uploaded, uploaded + n as u64 - 1, size))
                    .header("Digest", format!("SHA1={}", base64::engine::general_purpose::STANDARD.encode(part_sha)))
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(buf[..n].to_vec())
                    .send()
                    .await?;
            }
            let part = self.read_json(response, "上传分片").await?;
            parts.push(json!({
                "part_id": part.get("part_id"),
                "offset": uploaded,
                "size": n as u64,
                "sha1": format!("{:x}", part_sha),
            }));
            uploaded += n as u64;
            whole.update(&buf[..n]);
            (ctx.progress)(UploadProgress::Uploading(uploaded));
            if uploaded >= size {
                break;
            }
        }
        // commit：整文件 SHA1 放摘要头；attributes 里的 name 以会话创建时为准
        let digest = base64::engine::general_purpose::STANDARD.encode(whole.finalize());
        let token = self.ensure_access().await?;
        let response = self.net.client()
                        .post(&commit_url)
            .bearer_auth(token)
            .header("Digest", format!("SHA1={digest}"))
            .json(&json!({ "parts": parts, "attributes": { "name": name } }))
            .send()
            .await?;
        self.read_json(response, "完成上传").await?;
        (ctx.progress)(UploadProgress::Uploading(size));
        Ok(())
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        let Some(fid) = fids.first() else {
            return Err(AppError::Invalid("没有选择要分享的文件".into()));
        };
        if fids.len() > 1 {
            return Err(AppError::Unsupported("Box 一次分享多个文件"));
        }
        if options.password.is_some() {
            return Err(AppError::Unsupported("Box 分享的提取码"));
        }
        let fid = &enc_fid(fid);
        let item_type = self
            .api("读取文件信息", |token| {
                self.net.client()
                    .get(format!("{API}/files/{fid}?fields=type,id,name"))
                    .bearer_auth(token)
                    .send()
            })
            .await
            .map(|v| v.get("type").and_then(Value::as_str).unwrap_or("file").to_owned())
            .unwrap_or_else(|_| "file".to_owned());
        let value = self
            .api("创建分享", |token| {
                self.net.client()
                    .put(format!("{API}/{item_type}s/{fid}"))
                    .bearer_auth(token)
                    .json(&json!({ "shared_link": { "access": "open" } }))
                    .send()
            })
            .await?;
        let url = value
            .pointer("/shared_link/url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("Box 没有返回分享链接".into()))?
            .to_owned();
        Ok(ShareLink { url, password: None, expires_at: None, warning: Some("Box 分享不支持有效期与提取码".into()) })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            self.patch_item(fid, json!({ "parent": { "id": target_fid } }), "移动").await?;
        }
        Ok(())
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            let fid = &enc_fid(fid);
            let files = {
                let token = self.ensure_access().await?;
                let response = self.net.client()
                            .post(format!("{API}/files/{fid}/copy"))
                    .bearer_auth(token)
                    .json(&json!({ "parent": { "id": target_fid } }))
                    .send()
                    .await?;
                let status = response.status();
                if status.as_u16() == 404 {
                    None
                } else {
                    Some(self.read_json(response, "复制").await?)
                }
            };
            if files.is_none() {
                self.api("复制", |token| {
                    self.net.client()
                        .post(format!("{API}/folders/{fid}/copy"))
                        .bearer_auth(token)
                        .json(&json!({ "parent": { "id": target_fid } }))
                        .send()
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("Box 回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("Box 回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("Box 回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("Box 清空回收站"))
    }

    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let value = self
            .api("搜索", |token| {
                self.net.client()
                    .get(format!("{API}/search"))
                    .query(&[
                        ("query", &keyword),
                        ("type", &"file,folder"),
                        ("limit", &"50"),
                        ("fields", &"type,id,name,size,modified_at"),
                    ])
                    .bearer_auth(token)
                    .send()
            })
            .await?;
        let mut out = Vec::new();
        if let Some(entries) = value.get("entries").and_then(Value::as_array) {
            for entry in entries {
                if let Some(file) = Self::item_to_file(entry) {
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
