//! 百度网盘开放平台（官方 xpan API，与 cookie 驱动是两套体系）。
//!
//! 授权走 OAuth 浏览器流程（用户在 pan.baidu.com/union 注册应用，
//! 回调域填 http://localhost:53682/，app_key/app_secret 在授权页随表单传入）。
//! access_token 30 天有效，refresh_token 续期；
//! 所有 API 调用把 access_token 放在 query 参数或表单里（Baidu xpan 风格）。
//! fid 就是文件路径（fid "/" 为根目录）；删除 = 移入百度回收站（可恢复）。
//! 下载直链必须带 "netdisk" 系 UA（缺了会 403）；分享接口不在开放平台内 → 不支持。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use md5::{Digest, Md5};
use serde_json::{json, Value};

use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

use super::{Drive, DriveFile, DownloadLink, Quota, ShareLink, ShareOptions, UploadCtx, UploadProgress};

const API: &str = "https://pan.baidu.com/rest/2.0/xpan";
const PCS_UPLOAD: &str = "https://d.pcs.baidu.com/rest/2.0/pcs/superfile2";
const OAUTH_TOKEN: &str = "https://openapi.baidu.com/oauth/2.0/token";
/// 下载直链要求的 UA（缺 netdisk 字样会被 CDN 403）
const DOWNLOAD_UA: &str = "netdisk;P2SP;2.2.91.136;netdisk;10.0.30";
/// 大文件分片 4 MiB（百度预创建流程的分片粒度）
const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
/// access_token 30 天有效；提前 5 天续期
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 86400);

pub struct BaiduOpen {
    http: reqwest::Client,
    account_id: String,
    credentials: Credentials,
    app_key: String,
    app_secret: String,
    refresh_token: Mutex<String>,
    access: Mutex<(String, Instant)>,
    refreshing: tokio::sync::Mutex<()>,
}

impl BaiduOpen {
    pub async fn login(http: reqwest::Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        // OAuth 授权后凭据里有 refreshToken；手动粘贴也接受
        let refresh = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("缺少百度开放平台的刷新令牌，请重新授权登录".into()))?;
        let drive = Self {
            http,
            account_id,
            credentials: credentials.clone(),
            app_key: credentials
                .get("clientId")
                .or_else(|| credentials.get("appKey"))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Auth("缺少百度开放平台的 appKey，请重新授权登录".into()))?
                .to_owned(),
            app_secret: credentials
                .get("clientSecret")
                .or_else(|| credentials.get("appSecret"))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Auth("缺少百度开放平台的 appSecret，请重新授权登录".into()))?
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
        credentials.insert("clientId".to_owned(), self.app_key.clone());
        credentials.insert("clientSecret".to_owned(), self.app_secret.clone());
        if let Err(e) = secrets::save(&self.account_id, &credentials) {
            eprintln!("[allpan] 百度开放平台令牌保存失败，重启后可能需要重新登录：{e}");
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
        let response = self
            .http
            .post(OAUTH_TOKEN)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("client_id", self.app_key.as_str()),
                ("client_secret", self.app_secret.as_str()),
            ])
            .send()
            .await?;
        let status = response.status();
        let value: Value = serde_json::from_slice(&response.bytes().await?).map_err(|e| {
            AppError::Auth(format!("百度开放平台刷新登录态失败：响应无法解析（HTTP {}，{e}）", status.as_u16()))
        })?;
        if let Some(error) = value.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let description = value.get("error_description").and_then(Value::as_str).unwrap_or_default();
            return Err(AppError::Auth(format!(
                "百度开放平台登录态已失效（{error} {description}）：请删除账号后重新授权登录"
            )));
        }
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Auth("百度开放平台刷新登录态失败：没有返回 access token".into()))?
            .to_owned();
        // 30 天有效期
        let expires_in = value.get("expires_in").and_then(Value::as_i64).unwrap_or(2_592_000).max(120) as u64;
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

    /// xpan 的响应形如 {errno: 0, ...}；errno 非 0 时把官方错误码语义透传出来
    async fn read_json(&self, response: reqwest::Response, step: &str) -> Result<Value> {
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]);
            eprintln!("[allpan] 百度开放平台 {step} 的响应无法解析（HTTP {}）：{head}", status.as_u16());
            AppError::Api(format!("百度开放平台 {step}失败：返回了无法识别的内容（HTTP {}）", status.as_u16()))
        })?;
        let errno = value.get("errno").and_then(Value::as_i64).unwrap_or(0);
        if errno != 0 {
            return Err(AppError::Api(format!("百度开放平台 {step}失败：{}（errno {errno}）", errno_message(errno))));
        }
        Ok(value)
    }

    /// 带 access_token 的 RPC 调用；401/AccessToken 失效时强制刷新重试一次
    async fn rpc<F, Fut>(&self, step: &str, build: F) -> Result<Value>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        let token = self.ensure_access().await?;
        let response = build(token.clone()).await?;
        // access_token 失效时百度返回 401 或 errno -6（可达 200）
        if response.status().as_u16() == 401 {
            let token = self.force_refresh().await?;
            let response = build(token).await?;
            return self.read_json(response, step).await;
        }
        let value = self.read_json(response, step).await?;
        if value.get("errno").and_then(Value::as_i64) == Some(-6) {
            let token = self.force_refresh().await?;
            let response = build(token).await?;
            return self.read_json(response, step).await;
        }
        let _ = token;
        Ok(value)
    }

    fn entry_to_file(entry: &Value) -> Option<DriveFile> {
        let path = entry.get("path").and_then(Value::as_str)?;
        Some(DriveFile {
            fid: path.to_owned(),
            name: entry
                .get("server_filename")
                .and_then(Value::as_str)
                .unwrap_or(path.rsplit('/').next().unwrap_or_default())
                .to_owned(),
            is_dir: entry.get("isdir").and_then(Value::as_i64).unwrap_or(0) == 1,
            size: entry.get("size").and_then(Value::as_u64).filter(|n| *n > 0),
            time: entry
                .get("server_mtime")
                .and_then(Value::as_i64)
                .and_then(super::format_unix),
        })
    }
}

/// xpan 常见 errno 的中文语义（完整表见官方文档，挑高频的）
fn errno_message(errno: i64) -> &'static str {
    match errno {
        -6 => "登录态失效，请重新授权",
        -7 => "文件或目录名错误或存在非法字符",
        -8 => "文件或目录已存在",
        -9 => "文件或目录不存在",
        -10 => "云端文件数量已达上限",
        -70 => "提交的 API 调用次数超限",
        12 => "分享发生了错误（当前账号不支持该操作）",
        111 => "access token 失效，请重新授权",
        _ => "接口返回错误",
    }
}

#[async_trait]
impl Drive for BaiduOpen {
    async fn quota(&self) -> Result<Quota> {
        let value = self
            .rpc("读取容量", |token| {
                self.http
                    .get(format!("{API}/api/quota"))
                    .query(&[("access_token", token.as_str()), ("checkfree", "1"), ("checkexpire", "1")])
                    .send()
            })
            .await?;
        Ok(Quota {
            total: value.get("total").and_then(Value::as_u64).unwrap_or(0),
            used: value.get("used").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let dir = if fid.is_empty() || fid == "/" { "/" } else { fid };
        let value = self
            .rpc("读取列表", |token| {
                self.http
                    .get(format!("{API}/file"))
                    .query(&[
                        ("method", "list"),
                        ("access_token", token.as_str()),
                        ("dir", dir),
                        ("limit", "1000"),
                        ("web", "1"),
                    ])
                    .send()
            })
            .await?;
        let mut out = Vec::new();
        if let Some(list) = value.get("list").and_then(Value::as_array) {
            for entry in list {
                if let Some(file) = Self::entry_to_file(entry) {
                    out.push(file);
                }
            }
        }
        // xpan list 单次最多 1000 条；超出时提示（官方无游标分页）
        if out.len() >= 1000 {
            eprintln!("[allpan] 百度开放平台目录 {dir} 超过 1000 项，列表可能不完整");
        }
        Ok(out)
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let path = format!("{}/{}", parent_fid.trim_end_matches('/'), name);
        self
            .rpc("新建文件夹", |token| {
                self.http
                    .post(format!("{API}/file"))
                    .query(&[("method", "create"), ("access_token", token.as_str())])
                    .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&[("path", path.as_str()), ("rtype", "1")])
                    .send()
            })
            .await?;
        Ok(DriveFile { fid: path, name: name.to_owned(), is_dir: true, size: None, time: Some(super::now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let filelist = json!([{ "path": fid, "newname": name }]).to_string();
        self.rpc("重命名", |token| {
            self.http
                .post(format!("{API}/file"))
                .query(&[("method", "filemanager"), ("access_token", token.as_str()), ("operate", "rename")])
                .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .form(&[("filelist", filelist.as_str())])
                .send()
        })
        .await?;
        Ok(())
    }

    /// 删除 = 移入百度回收站（可恢复）
    async fn delete(&self, fids: &[String]) -> Result<()> {
        let filelist = json!(fids).to_string();
        self.rpc("删除", |token| {
            self.http
                .post(format!("{API}/file"))
                .query(&[("method", "filemanager"), ("access_token", token.as_str()), ("operate", "delete")])
                .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .form(&[("filelist", filelist.as_str())])
                .send()
        })
        .await?;
        Ok(())
    }

    /// 下载 = dlink 302 到 CDN；CDN 校验 UA，必须带 netdisk 系 UA
    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let token = self.ensure_access().await?;
        let response = self
            .http
            .get(format!("{API}/file"))
            .query(&[("method", "download"), ("access_token", token.as_str()), ("path", fid)])
            .header(reqwest::header::USER_AGENT, DOWNLOAD_UA)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let errno = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("errno").and_then(Value::as_i64))
                .unwrap_or(0);
            return Err(AppError::Api(format!(
                "百度开放平台获取下载地址失败：{}（errno {errno}）",
                errno_message(errno)
            )));
        }
        // dlink 是 302 后的最终地址（客户端跟随即可）；直链要求同样的 UA
        let url = response.url().to_string();
        Ok(DownloadLink {
            url,
            size: None,
            headers: vec![("User-Agent", DOWNLOAD_UA.to_owned())],
        })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        // 直接 create（rtype=1 时已存在会返回 fs_id 而不报错）
        let path = format!("{}/{}", parent_fid.trim_end_matches('/'), name);
        self
            .rpc("确保目录", |token| {
                self.http
                    .post(format!("{API}/file"))
                    .query(&[("method", "create"), ("access_token", token.as_str())])
                    .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&[("path", path.as_str()), ("rtype", "1")])
                    .send()
            })
            .await?;
        Ok(path)
    }

    /// 预创建 + 分片上传 + create：官方大文件流程，任意大小可用
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        let path = format!("{}/{}", parent_fid.trim_end_matches('/'), name);
        // 空文件走单请求 upload（预创建流程表达不了 0 字节 block_list）
        if size == 0 {
            let token = self.ensure_access().await?;
            let form = reqwest::multipart::Form::new().part(
                "file",
                reqwest::multipart::Part::bytes(Vec::new()).file_name(name.to_owned()),
            );
            let response = self
                .http
                .post(format!("{API}/file"))
                .query(&[("method", "upload"), ("access_token", token.as_str()), ("path", path.as_str())])
                .multipart(form)
                .send()
                .await?;
            self.read_json(response, "完成上传").await?;
            (ctx.progress)(UploadProgress::Uploading(0));
            return Ok(());
        }

        // 1. 分块 MD5 列表 + 整文件读取分片
        let mut file = tokio::fs::File::open(src).await?;
        let mut chunk = vec![0u8; CHUNK_SIZE as usize];
        let mut blocks: Vec<String> = Vec::new();
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        use tokio::io::AsyncReadExt;
        loop {
            let n = file.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            let md5 = format!("{:x}", Md5::digest(&chunk[..n]));
            blocks.push(md5);
            chunks.push(chunk[..n].to_vec());
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Invalid("上传已取消".into()));
            }
        }
        (ctx.progress)(UploadProgress::Hashing(size));

        // 2. precreate → uploadid
        let block_list = json!(blocks).to_string();
        let pre = self
            .rpc("发起上传", |token| {
                self.http
                    .post(format!("{API}/file"))
                    .query(&[("method", "precreate"), ("access_token", token.as_str())])
                    .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&[
                        ("path", path.as_str()),
                        ("size", size.to_string().as_str()),
                        ("isdir", "0"),
                        ("autoinit", "1"),
                        ("block_list", block_list.as_str()),
                        ("rtype", "1"),
                    ])
                    .send()
            })
            .await?;
        let upload_id = pre
            .get("uploadid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("百度开放平台没有返回 uploadid".into()))?
            .to_owned();

        // 3. 逐分片上传到 PCS 网关
        for (index, part) in chunks.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Invalid("上传已取消".into()));
            }
            let token = self.ensure_access().await?;
            let form = reqwest::multipart::Form::new()
                .text("path", path.clone())
                .text("type", "object")
                .text("uploadid", upload_id.clone())
                .part("file", reqwest::multipart::Part::bytes(part.clone()));
            let response = self
                .http
                .post(PCS_UPLOAD)
                .query(&[
                    ("method", "upload"),
                    ("access_token", token.as_str()),
                    ("type", "object"),
                    ("uploadid", upload_id.as_str()),
                    ("path", path.as_str()),
                ])
                .multipart(form)
                .send()
                .await?;
            self.read_json(response, "上传分片").await?;
            (ctx.progress)(UploadProgress::Uploading(((index + 1) * CHUNK_SIZE as usize).min(size as usize) as u64));
        }

        // 4. create：通知服务端合并
        let value = self
            .rpc("完成上传", |token| {
                self.http
                    .post(format!("{API}/file"))
                    .query(&[("method", "create"), ("access_token", token.as_str())])
                    .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&[
                        ("path", path.as_str()),
                        ("size", size.to_string().as_str()),
                        ("isdir", "0"),
                        ("rtype", "1"),
                        ("uploadid", upload_id.as_str()),
                        ("block_list", block_list.as_str()),
                    ])
                    .send()
            })
            .await?;
        if value.get("is_complete").and_then(Value::as_i64) != Some(1) {
            eprintln!("[allpan] 百度开放平台合并响应未标记 is_complete，等待服务端异步合并");
        }
        (ctx.progress)(UploadProgress::Uploading(size));
        Ok(())
    }

    async fn share(&self, _fids: &[String], _options: &ShareOptions) -> Result<ShareLink> {
        Err(AppError::Unsupported("百度开放平台的分享"))
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        let dest = target_fid.trim_end_matches('/').to_owned();
        let filelist = json!(
            fids
                .iter()
                .map(|fid| {
                    let name = fid.rsplit('/').next().unwrap_or_default();
                    json!({ "path": fid, "dest": dest, "newname": name })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        self.rpc("移动", |token| {
            self.http
                .post(format!("{API}/file"))
                .query(&[("method", "filemanager"), ("access_token", token.as_str()), ("operate", "move")])
                .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .form(&[("filelist", filelist.as_str())])
                .send()
        })
        .await?;
        Ok(())
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        let dest = target_fid.trim_end_matches('/').to_owned();
        let filelist = json!(
            fids
                .iter()
                .map(|fid| {
                    let name = fid.rsplit('/').next().unwrap_or_default();
                    json!({ "path": fid, "dest": dest, "newname": name })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        self.rpc("复制", |token| {
            self.http
                .post(format!("{API}/file"))
                .query(&[("method", "filemanager"), ("access_token", token.as_str()), ("operate", "copy")])
                .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .form(&[("filelist", filelist.as_str())])
                .send()
        })
        .await?;
        Ok(())
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("百度开放平台的回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("百度开放平台的回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("百度开放平台的回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("百度开放平台的回收站"))
    }

    async fn search(&self, _keyword: &str) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("百度开放平台的全盘搜索"))
    }
}
