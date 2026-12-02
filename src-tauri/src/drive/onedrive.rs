//! OneDrive（Microsoft Graph v1.0，global 区）。
//!
//! OAuth 登录拿到 refresh token（见 oauth_login），连接时换 access token；
//! Graph 的访问令牌约 1 小时过期，过期前主动刷新，401 时强制刷新重试一次。
//! fid 用 Graph 的 item id，根目录固定 "root"（Graph 自身的别名）。
//! 删除是移入 OneDrive 回收站；Graph v1.0 不暴露个人版回收站接口，回收站能力不支持。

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

const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const OAUTH_TOKEN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
/// 世纪互联（国内版）的 Graph 和登录域；refresh token 用凭据里的 region=cn 切换
const GRAPH_CN: &str = "https://microsoftgraph.chinacloudapi.cn/v1.0";
const OAUTH_TOKEN_CN: &str = "https://login.partner.microsoftonline.cn/common/oauth2/v2.0/token";
/// 内置公共应用凭据；凭据里带了 clientId/clientSecret 时以凭据为准
const DEFAULT_CLIENT_ID: &str = "b15665d9-eda6-4092-8539-0eec376afd59";
const DEFAULT_CLIENT_SECRET: &str = "qtyfaBBYA403=unZUP40~_#";
/// 上传分片 8 MiB（Graph 上限 60MiB/片，8MiB 是失败重试代价最低的常用档）
const CHUNK_SIZE: u64 = 8 * 1024 * 1024;
/// 提前 5 分钟刷新，避免请求途中过期
const TOKEN_MARGIN: Duration = Duration::from_secs(300);

pub struct OneDrive {
    http: reqwest::Client,
    account_id: String,
    credentials: Credentials,
    client_id: String,
    client_secret: String,
    /// Graph API 根地址（global / 世纪互联随凭据 region 切换）
    graph: &'static str,
    /// 刷新令牌的登录域端点（同 region 切换）
    oauth_token: &'static str,
    refresh_token: Mutex<String>,
    /// (access_token, 失效时间)
    access: Mutex<(String, Instant)>,
    /// 串行化刷新，避免并发请求拿同一个 refresh token 刷两次
    refreshing: tokio::sync::Mutex<()>,
}

impl OneDrive {
    pub async fn login(http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        let refresh = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("缺少 OneDrive 的刷新令牌，请重新登录".into()))?;
        // region=cn 走世纪互联；cn 区没有内置公共应用（21Vianet 应用体系独立），
        // 授权登录只覆盖 global，cn 靠手动粘贴 refresh token
        let is_cn = credentials.get("region").map(|s| s.trim().eq_ignore_ascii_case("cn")).unwrap_or(false);
        let drive = Self {
            http,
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
            graph: if is_cn { GRAPH_CN } else { GRAPH },
            oauth_token: if is_cn { OAUTH_TOKEN_CN } else { OAUTH_TOKEN },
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
            eprintln!("[allpan] OneDrive 令牌保存失败，重启后可能需要重新登录：{e}");
        }
    }

    /// 拿一个没过期的 access token；快过期就先刷新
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
        let response = self
            .http
            .post(self.oauth_token)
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
            AppError::Auth(format!("OneDrive 刷新登录态失败：响应无法解析（HTTP {}，{e}）", status.as_u16()))
        })?;
        if let Some(error) = value.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Err(AppError::Auth(format!(
                "OneDrive 登录态已失效（{error}）：请删除账号后重新登录"
            )));
        }
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("OneDrive 刷新登录态失败：没有返回 access token".into()))?
            .to_owned();
        let expires_in = value
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600)
            .max(120) as u64;
        if let Some(rotated) = value.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            *self.refresh_token.lock().expect("rt lock") = rotated.to_owned();
            self.save_credentials().await;
        }
        *self.access.lock().expect("access lock") = (access.clone(), Instant::now() + Duration::from_secs(expires_in));
        Ok(access)
    }

    /// 401 时强制刷新一次再重试（闭包式，RequestBuilder 不能复用）
    async fn api<F, Fut>(&self, step: &str, build: F) -> Result<Value>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        let token = self.ensure_access().await?;
        let response = build(token).await?;
        let status = response.status();
        if status.as_u16() == 401 {
            let token = self.force_refresh().await?;
            let response = build(token).await?;
            return self.read_json(response, step).await;
        }
        self.read_json(response, step).await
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
            eprintln!("[allpan] OneDrive {step} 的响应无法解析（HTTP {}）：{head}", status.as_u16());
            AppError::Api(format!("OneDrive {step}失败：返回了无法识别的内容（HTTP {}）", status.as_u16()))
        })?;
        if let Some(message) = value.pointer("/error/message").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Err(AppError::Api(format!("OneDrive {step}失败：{message}")));
        }
        Ok(value)
    }

    fn item_to_file(item: &Value) -> Option<DriveFile> {
        let fid = item.get("id").and_then(Value::as_str)?;
        let name = item.get("name").and_then(Value::as_str)?;
        Some(DriveFile {
            fid: fid.to_owned(),
            name: name.to_owned(),
            is_dir: item.get("folder").is_some_and(Value::is_object),
            size: item.get("size").and_then(Value::as_u64).filter(|n| *n > 0),
            time: item.get("lastModifiedDateTime").and_then(Value::as_str).and_then(format_time),
        })
    }
}

#[async_trait]
impl Drive for OneDrive {
    async fn quota(&self) -> Result<Quota> {
        let value = self.api("读取容量", |token| {
            self.http
                .get(format!("{graph}/me/drive", graph = self.graph))
                .bearer_auth(token)
                .send()
        })
        .await?;
        let used = value.pointer("/quota/used").and_then(Value::as_u64).unwrap_or(0);
        let total = value.pointer("/quota/total").and_then(Value::as_u64).unwrap_or(0);
        Ok(Quota { used, total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let fid = if fid.is_empty() { "root" } else { fid };
        let mut url = format!("{graph}/me/drive/items/{fid}/children?$top=999&$select=id,name,folder,file,size,lastModifiedDateTime", graph = self.graph);
        let mut out = Vec::new();
        for _ in 0..super::MAX_LIST_PAGES {
            let value = self.api("读取列表", |token| self.http.get(&url).bearer_auth(token).send()).await?;
            if let Some(items) = value.get("value").and_then(Value::as_array) {
                out.extend(items.iter().filter_map(Self::item_to_file));
            }
            let Some(next) = value.get("@odata.nextLink").and_then(Value::as_str) else {
                return Ok(out);
            };
            url = next.to_owned();
        }
        Err(AppError::Api("OneDrive 目录翻页超出上限，请减少单层文件数量".into()))
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        // conflictBehavior=rename：同名自动改名，和其余网盘的上传行为一致
        let value = self
            .api("新建文件夹", |token| {
                self.http
                    .post(format!("{graph}/me/drive/items/{parent_fid}/children", graph = self.graph))
                    .bearer_auth(token)
                    .json(&json!({ "name": name, "folder": {}, "@name.conflictBehavior": "rename" }))
                    .send()
            })
            .await?;
        Self::item_to_file(&value).ok_or_else(|| AppError::Api("OneDrive 新建文件夹成功但没有返回目录信息".into()))
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        self.api("重命名", |token| {
            self.http
                .patch(format!("{graph}/me/drive/items/{fid}", graph = self.graph))
                .bearer_auth(token)
                .json(&json!({ "name": name }))
                .send()
        })
        .await?;
        Ok(())
    }

    async fn delete(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            let token = self.ensure_access().await?;
            let response = self
                .http
                .delete(format!("{graph}/me/drive/items/{fid}", graph = self.graph))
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
                return Err(AppError::Api(format!("OneDrive 删除失败：{message}")));
            }
        }
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let value = self
            .api("获取下载地址", |token| {
                self.http
                    .get(format!("{graph}/me/drive/items/{fid}", graph = self.graph))
                    .bearer_auth(token)
                    .header("Prefer", "autorename=false")
                    .send()
            })
            .await?;
        let url = value
            .get("@microsoft.graph.downloadUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("OneDrive 没有返回下载地址（可能是文件夹）".into()))?
            .to_owned();
        Ok(DownloadLink { url, size: value.get("size").and_then(Value::as_u64), headers: Vec::new() })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        ensure_folder_by_list(self, parent_fid, name).await
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        // 建立上传会话；conflictBehavior=rename 同名自动改名不覆盖
        let session = self
            .api("发起上传", |token| {
                self.http
                    .post(format!("{graph}/me/drive/items/{parent_fid}:/{name}:/createUploadSession", graph = self.graph))
                    .bearer_auth(token)
                    .json(&json!({
                        "item": { "@microsoft.graph.conflictBehavior": "rename", "name": name }
                    }))
                    .send()
            })
            .await?;
        let upload_url = session
            .get("uploadUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("OneDrive 上传会话没有返回 uploadUrl".into()))?
            .to_owned();

        let mut file = tokio::fs::File::open(src).await?;
        let mut uploaded: u64 = 0;
        if size == 0 {
            // 空文件走一次性 PUT（上传会话的 Content-Range 表达不了 0 字节区间）
            let response = self.http.put(&upload_url).body(Vec::new()).send().await?;
            self.read_json(response, "完成上传").await?;
            (ctx.progress)(UploadProgress::Uploading(0));
            return Ok(());
        }
        let mut chunk = vec![0u8; CHUNK_SIZE as usize];
        use tokio::io::AsyncReadExt;
        loop {
            if ctx.cancel.is_cancelled() {
                // 取消时顺手关闭上传会话，别让服务端留着半成品
                let _ = self.http.delete(&upload_url).send().await;
                return Err(AppError::Invalid("上传已取消".into()));
            }
            let n = file.read(&mut chunk).await.map_err(AppError::Io)?;
            if n == 0 {
                break;
            }
            let end = uploaded + n as u64 - 1;
            let body = chunk[..n].to_vec();
            let mut response = self
                .http
                .put(&upload_url)
                .header("Content-Range", format!("bytes {uploaded}-{end}/{size}"))
                .body(body)
                .send()
                .await?;
            // 分片偶发 5xx（限流/网关抖动）重试一次；416 多半是会话已失效
            let status = response.status();
            if status.as_u16() >= 500 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                response = self
                    .http
                    .put(&upload_url)
                    .header("Content-Range", format!("bytes {uploaded}-{end}/{size}"))
                    .body(chunk[..n].to_vec())
                    .send()
                    .await?;
            }
            self.read_json(response, "上传分片").await?;
            uploaded += n as u64;
            (ctx.progress)(UploadProgress::Uploading(uploaded));
        }
        Ok(())
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        let Some(fid) = fids.first() else {
            return Err(AppError::Invalid("没有选择要分享的文件".into()));
        };
        if fids.len() > 1 {
            return Err(AppError::Unsupported("OneDrive 一次分享多个文件"));
        }
        if options.password.is_some() {
            return Err(AppError::Unsupported("OneDrive 分享的提取码"));
        }
        // createLink 的 expirationDateTime 只对企业版生效；个人版一律永久，明确告知
        let value = self
            .api("创建分享", |token| {
                self.http
                    .post(format!("{graph}/me/drive/items/{fid}/createLink", graph = self.graph))
                    .bearer_auth(token)
                    .json(&json!({ "type": "view", "scope": "anonymous" }))
                    .send()
            })
            .await?;
        let url = value
            .pointer("/link/webUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("OneDrive 没有返回分享链接".into()))?
            .to_owned();
        Ok(ShareLink { url, password: None, expires_at: None, warning: Some("OneDrive 分享不支持有效期与提取码".into()) })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            self.api("移动", |token| {
                self.http
                    .patch(format!("{graph}/me/drive/items/{fid}", graph = self.graph))
                    .bearer_auth(token)
                    .json(&json!({ "parentReference": { "id": target_fid } }))
                    .send()
            })
            .await?;
        }
        Ok(())
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        for fid in fids {
            // copy 是异步任务（202 + monitor URL）；提交成功即视为完成，
            // 服务端稍后完成拷贝，不在网盘里轮询 monitor
            let token = self.ensure_access().await?;
            let response = self
                .http
                .post(format!("{graph}/me/drive/items/{fid}/copy", graph = self.graph))
                .bearer_auth(token)
                .json(&json!({ "parentReference": { "id": target_fid } }))
                .send()
                .await?;
            let status = response.status();
            if !status.is_success() && status.as_u16() != 202 {
                return Err(AppError::Api(format!("OneDrive 复制失败（HTTP {}）", status.as_u16())));
            }
        }
        Ok(())
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("OneDrive 回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("OneDrive 回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("OneDrive 回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("OneDrive 回收站"))
    }

    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let mut url = format!("{graph}/me/drive/root/search(q='{keyword}')?$select=id,name,folder,file,size,lastModifiedDateTime&$top=50", graph = self.graph);
        let mut out = Vec::new();
        for _ in 0..3 {
            let value = self.api("搜索", |token| self.http.get(&url).bearer_auth(token).send()).await?;
            if let Some(items) = value.get("value").and_then(Value::as_array) {
                out.extend(items.iter().filter_map(Self::item_to_file));
                if out.len() >= super::SEARCH_LIMIT {
                    out.truncate(super::SEARCH_LIMIT);
                    return Ok(out);
                }
            }
            let Some(next) = value.get("@odata.nextLink").and_then(Value::as_str) else {
                return Ok(out);
            };
            url = next.to_owned();
        }
        Ok(out)
    }
}
