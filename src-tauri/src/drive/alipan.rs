//! 阿里云盘（网页版接口），凭据是网页端的 refresh token。
//!
//! 接口要求设备签名：本地生成一把 secp256k1 密钥，用 create_session 登记公钥，
//! 之后每个请求带上 x-device-id 和 x-signature。设备 ID 和私钥随凭据一起保存，
//! 重启后沿用同一个设备，不会在账号的设备列表里越积越多。
//!
//! 备份盘和资源库是两个 drive，所以 fid 的格式是 "{drive_id}:{file_id}"；
//! 两者都存在时根目录 "root" 是虚拟目录，只列出这两项。

use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use k256::ecdsa::SigningKey;
use md5::Md5;
use reqwest::{Client, StatusCode};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex;
use uuid::Uuid;
use percent_encoding::{CONTROLS, AsciiSet, percent_decode_str, utf8_percent_encode};

use chrono::{TimeDelta, Utc};

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, ShareRecord,
    UploadCtx, UploadProgress, format_time, now_time, public_url, share_session,
};
use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

const AUTH_URL: &str = "https://auth.alipan.com/v2/account/token";
const API: &str = "https://api.alipan.com";
const REFERER: &str = "https://www.alipan.com/";
/// 用户信息在独立的域名上，api 域名下的同名路径不返回 drive_id
const USER_INFO_URL: &str = "https://user.alipan.com/v2/user/get";
const SECP_APP_ID: &str = "5dde4e1bdf9e4966b387ba58f4b3fdc3";
/// 前端 DRIVE_KINDS.alipan.rootFid，同时也是阿里云盘各 drive 根目录的 file_id
const ROOT: &str = "root";
/// access token 到期前提前刷新的余量
const REFRESH_MARGIN: Duration = Duration::from_secs(300);
const PAGE_SIZE: u32 = 200;
const BATCH_SIZE: usize = 100;
/// 下载地址有效期；断点续传时会重新获取，所以不需要太长
const DOWNLOAD_EXPIRE_SECS: u32 = 4 * 3600;
const MB: u64 = 1024 * 1024;
/// 分片大小；超大文件按最多 10000 片的限制放大
const PART_SIZE: u64 = 10 * MB;
const MAX_PARTS: u64 = 10_000;
/// 一次获取多少个分片的上传地址（地址约一小时过期，不一次拿完）
const URL_BATCH: u32 = 50;
const PART_TIMEOUT: Duration = Duration::from_secs(600);
const HASH_BUF: usize = 1 << 20;
const HASH_REPORT: u64 = 16 * MB;

pub struct Alipan {
    http: Client,
    account_id: String,
    device_id: String,
    key: SigningKey,
    /// 签名只取决于设备和用户（ECDSA 按 RFC 6979 是确定性的），登录时算一次
    signature: String,
    session: Mutex<Session>,
    backup_drive: String,
    resource_drive: Option<String>,
}

struct Session {
    access_token: String,
    refresh_token: String,
    expires_at: Instant,
}

impl From<&Token> for Session {
    fn from(token: &Token) -> Self {
        Self {
            access_token: token.access_token.clone(),
            refresh_token: token.refresh_token.clone(),
            expires_at: Instant::now() + Duration::from_secs(token.expires_in),
        }
    }
}

impl Alipan {
    pub async fn login(http: Client, account_id: String, credentials: Credentials) -> Result<Self> {
        let refresh_token = credentials
            .get("refreshToken")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Invalid("请填写 Refresh Token".into()))?;
        let device_id = credentials.get("deviceId").cloned().unwrap_or_else(|| Uuid::new_v4().to_string());
        let key = match credentials
            .get("privateKey")
            .and_then(|h| hex::decode(h).ok())
            .and_then(|bytes| SigningKey::from_slice(&bytes).ok())
        {
            Some(key) => key,
            None => random_key()?,
        };

        // 不种子网页端的 access token：它属于网页客户端（只有 2 小时有效期，且下载范围受限，
        // 预览会 403），一律走和扫码登录相同的刷新链路，换取全量权限的令牌
        let token = request_token(&http, refresh_token).await?;
        let signature = sign(&key, &device_id, &token.user_id)?;
        let mut drive = Self {
            http,
            account_id,
            device_id,
            key,
            signature,
            session: Mutex::new(Session::from(&token)),
            backup_drive: token.default_drive_id.clone(),
            resource_drive: None,
        };
        // refresh token 用过一次就会轮换，拿到新的立刻写回；同时存下 access token / 用户 ID，
        // 重启时还能种子恢复（浏览器导入的令牌在有效期内不消耗刷新令牌）
        drive.save_credentials(&token)?;

        create_session(&drive.http, &drive.key, &token.refresh_token, drive.headers(&token.access_token)).await?;
        let headers = drive.headers(&token.access_token);
        // 备份盘 / 资源库的 drive_id 由用户服务返回；查不到时只能退回 token 里的默认盘
        match send::<UserInfo>(&drive.http, USER_INFO_URL, &json!({}), headers).await {
            Ok(Ok(user)) => {
                if let Some(backup) = user.backup_drive_id.filter(|id| !id.is_empty()) {
                    drive.backup_drive = backup;
                }
                drive.resource_drive =
                    user.resource_drive_id.filter(|id| !id.is_empty() && *id != drive.backup_drive);
            }
            Ok(Err(e)) => eprintln!("[allpan] 阿里云盘 user/get 失败：{}（{}）", e.message, e.code),
            Err(e) => eprintln!("[allpan] 阿里云盘 user/get 失败：{e}"),
        }
        eprintln!(
            "[allpan] 阿里云盘 drive：default={} backup={} resource={:?}",
            token.default_drive_id, drive.backup_drive, drive.resource_drive
        );
        Ok(drive)
    }

    fn save_credentials(&self, token: &Token) -> Result<()> {
        let credentials = Credentials::from([
            ("refreshToken".to_owned(), token.refresh_token.clone()),
            ("accessToken".to_owned(), token.access_token.clone()),
            ("userId".to_owned(), token.user_id.clone()),
            ("defaultDriveId".to_owned(), token.default_drive_id.clone()),
            ("deviceId".to_owned(), self.device_id.clone()),
            ("privateKey".to_owned(), hex::encode(self.key.to_bytes())),
        ]);
        secrets::save(&self.account_id, &credentials)
    }

    fn headers<'a>(&'a self, access_token: &'a str) -> Headers<'a> {
        Headers { access_token, device_id: &self.device_id, signature: &self.signature, share_token: None }
    }

    async fn access_token(&self) -> Result<String> {
        let mut session = self.session.lock().await;
        if Instant::now() + REFRESH_MARGIN >= session.expires_at {
            self.refresh(&mut session).await?;
        }
        Ok(session.access_token.clone())
    }

    /// 服务端判定 token 失效时调用；并发请求同时失败时只有第一个会真正刷新
    async fn renew(&self, stale_token: &str) -> Result<()> {
        let mut session = self.session.lock().await;
        if session.access_token == stale_token {
            self.refresh(&mut session).await?;
        }
        Ok(())
    }

    /// 调用方持有 session 锁，避免并发刷新时用同一个已轮换掉的 refresh token
    async fn refresh(&self, session: &mut Session) -> Result<()> {
        let token = request_token(&self.http, &session.refresh_token).await?;
        // 服务端已经轮换了 refresh token，先更新内存，保存失败也不能让这个账号就此失效
        *session = Session::from(&token);
        if let Err(e) = self.save_credentials(&token) {
            eprintln!("[allpan] 阿里云盘新令牌保存失败，重启后可能需要重新登录：{e}");
        }
        create_session(&self.http, &self.key, &session.refresh_token, self.headers(&session.access_token)).await
    }

    /// 带鉴权的 POST；token 失效或设备会话失效时修复一次再重试
    async fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T> {
        self.post_with(path, body, None).await
    }

    /// share_token 用于访问别人的分享（请求头 x-share-token）
    async fn post_with<T: DeserializeOwned>(&self, path: &str, body: Value, share_token: Option<&str>) -> Result<T> {
        let token = self.access_token().await?;
        let err = match send(&self.http, path, &body, self.headers(&token).share(share_token)).await? {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        match err.code.as_str() {
            "AccessTokenInvalid" | "AccessTokenExpired" => self.renew(&token).await?,
            "DeviceSessionSignatureInvalid" | "UserDeviceOffline" => {
                let session = self.session.lock().await;
                create_session(&self.http, &self.key, &session.refresh_token, self.headers(&session.access_token))
                    .await?;
            }
            _ => return Err(err.into_app_error()),
        }
        let token = self.access_token().await?;
        send(&self.http, path, &body, self.headers(&token).share(share_token)).await?.map_err(ApiError::into_app_error)
    }

    /// 拆出 (drive_id, file_id)；None 表示虚拟根目录
    fn resolve<'a>(&'a self, fid: &'a str) -> Result<Option<(&'a str, &'a str)>> {
        if fid == ROOT {
            return Ok(match self.resource_drive {
                Some(_) => None,
                None => Some((self.backup_drive.as_str(), ROOT)),
            });
        }
        fid.split_once(':')
            .map(Some)
            .ok_or_else(|| AppError::Invalid(format!("无效的文件标识：{fid}")))
    }

    /// 作为父目录使用的位置，虚拟根目录下不能直接新建
    fn folder_target<'a>(&'a self, fid: &'a str) -> Result<(&'a str, &'a str)> {
        self.resolve(fid)?
            .ok_or_else(|| AppError::Invalid("请先进入备份盘或资源库".into()))
    }

    /// 要修改的文件本身，根目录不能重命名或删除
    fn file_target<'a>(&'a self, fid: &'a str) -> Result<(&'a str, &'a str)> {
        match self.resolve(fid)? {
            Some((drive_id, file_id)) if file_id != ROOT => Ok((drive_id, file_id)),
            _ => Err(AppError::Invalid("不能修改网盘根目录".into())),
        }
    }

    fn virtual_roots(&self) -> Vec<DriveFile> {
        let folder = |drive_id: &str, name: &str| DriveFile {
            fid: format!("{drive_id}:{ROOT}"),
            name: name.to_owned(),
            is_dir: true,
            size: None,
            time: None,
        };
        let mut roots = vec![folder(&self.backup_drive, "备份盘")];
        if let Some(resource) = &self.resource_drive {
            roots.push(folder(resource, "资源库"));
        }
        roots
    }
}

#[async_trait]
impl Drive for Alipan {
    async fn quota(&self) -> Result<Quota> {
        let capacity: Capacity = self.post("/adrive/v1/user/driveCapacityDetails", json!({})).await?;
        Ok(Quota { used: capacity.drive_used_size, total: capacity.drive_total_size })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let Some((drive_id, file_id)) = self.resolve(fid)? else {
            return Ok(self.virtual_roots());
        };
        let mut files = Vec::new();
        let mut marker = String::new();
        let mut pager = super::Pager::new();
        loop {
            let page: ListPage = self
                .post(
                    "/adrive/v3/file/list",
                    json!({
                        "drive_id": drive_id,
                        "parent_file_id": file_id,
                        "limit": PAGE_SIZE,
                        "marker": marker,
                        "order_by": "name",
                        "order_direction": "ASC",
                    }),
                )
                .await?;
            files.extend(page.items.into_iter().map(|item| item.into_file(drive_id)));
            match page.next_marker {
                Some(next) if !next.is_empty() => {
                    pager.advance(&next)?;
                    marker = next;
                }
                _ => break,
            }
        }
        Ok(files)
    }

    /// 备份盘和资源库都搜
    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let escaped = keyword.replace('\\', "\\\\").replace('"', "\\\"");
        let query = format!("name match \"{escaped}\"");
        let mut drives = vec![self.backup_drive.as_str()];
        drives.extend(self.resource_drive.as_deref());
        let mut files = Vec::new();
        for drive_id in drives {
            let page: ListPage = self
                .post(
                    "/adrive/v3/file/search",
                    json!({
                        "drive_id": drive_id,
                        "query": query,
                        "limit": super::SEARCH_LIMIT,
                        "order_by": "name ASC",
                    }),
                )
                .await?;
            files.extend(page.items.into_iter().map(|item| item.into_file(drive_id)));
        }
        files.truncate(super::SEARCH_LIMIT);
        Ok(files)
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let (fid, exist) = self.make_folder(parent_fid, name).await?;
        if exist {
            return Err(AppError::Invalid("已存在同名文件或文件夹".into()));
        }
        Ok(DriveFile {
            fid,
            name: name.to_owned(),
            is_dir: true,
            size: None,
            time: Some(now_time()),
        })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let (drive_id, file_id) = self.file_target(fid)?;
        let _: IgnoredAny = self
            .post(
                "/v3/file/update",
                json!({ "drive_id": drive_id, "file_id": file_id, "name": name, "check_name_mode": "refuse" }),
            )
            .await?;
        Ok(())
    }

    async fn delete(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            let (drive_id, file_id) = self.file_target(fid)?;
            let _: IgnoredAny = self
                .post("/v2/recyclebin/trash", json!({ "drive_id": drive_id, "file_id": file_id }))
                .await?;
        }
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let (drive_id, file_id) = self.file_target(fid)?;
        let link: DownloadUrl = self
            .post(
                "/v2/file/get_download_url",
                json!({ "drive_id": drive_id, "file_id": file_id, "expire_sec": DOWNLOAD_EXPIRE_SECS }),
            )
            .await?;
        if link.url.is_empty() {
            return Err(AppError::Api("没有拿到下载地址".into()));
        }
        public_url(&link.url)?;
        // 下载地址校验 Referer，不带会返回 403
        // 接口签发的链接是混合编码的（有的参数 %2F 转义、有的裸放），而 CDN 重算签名
        // 对查询串的编码形式敏感；同时被签名的头只有 Referer，它的值由签发方决定——
        // 网页端令牌签发的链接可能绑定了不同的来源形式。编码 × Referer 逐个组合预检，
        // 用 1 字节的 Range 挑出服务端认可的那一种，预览和下载都按它走
        let variants = download_url_variants(&link.url);
        const REFERER_VARIANTS: [&str; 5] = [
            REFERER,
            "https://www.alipan.com",
            "https://www.aliyundrive.com/",
            "https://www.aliyundrive.com",
            "",
        ];
        for (rindex, referer) in REFERER_VARIANTS.iter().enumerate() {
            for (qindex, url) in variants.iter().enumerate() {
                let mut request = self.http.get(url).header(reqwest::header::RANGE, "bytes=0-0");
                if !referer.is_empty() {
                    request = request.header("Referer", *referer);
                }
                let response = request.send().await?;
                if response.status().is_success() {
                    eprintln!(
                        "[allpan] 阿里云盘 drive：下载链接预检通过（Referer 变体 {}，编码变体 {}）",
                        rindex + 1,
                        qindex + 1
                    );
                    let headers = if referer.is_empty() {
                        Vec::new()
                    } else {
                        vec![("Referer", (*referer).to_owned())]
                    };
                    return Ok(DownloadLink { url: url.clone(), size: link.size, headers });
                }
            }
        }
        // 全部组合都被拒：把原样链接交回预览流程，它会记录 CDN 的完整拒绝原因
        Ok(DownloadLink { url: link.url, size: link.size, headers: vec![("Referer", REFERER.to_owned())] })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        Ok(self.make_folder(parent_fid, name).await?.0)
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.batch_transfer(BatchOp::Move, fids, target_fid).await
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.batch_transfer(BatchOp::Copy, fids, target_fid).await
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        let mut files = Vec::new();
        for drive_id in self.all_drives() {
            let mut marker = String::new();
            let mut pager = super::Pager::new();
            loop {
                let page: ListPage = self
                    .post(
                        "/adrive/v2/recyclebin/list",
                        json!({
                            "drive_id": drive_id,
                            "limit": PAGE_SIZE,
                            "marker": marker,
                            "order_by": "name",
                            "order_direction": "DESC",
                        }),
                    )
                    .await?;
                for item in page.items {
                    let trashed = item.trashed_at.as_deref().and_then(format_time);
                    let mut file = item.into_file(drive_id);
                    if trashed.is_some() {
                        file.time = trashed;
                    }
                    files.push(file);
                }
                match page.next_marker {
                    Some(next) if !next.is_empty() => {
                        pager.advance(&next)?;
                        marker = next;
                    }
                    _ => break,
                }
            }
        }
        Ok(files)
    }

    async fn restore(&self, fids: &[String]) -> Result<()> {
        let bodies = self.trash_bodies(fids)?;
        self.batch("恢复", "/recyclebin/restore", bodies).await
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        let bodies = self.trash_bodies(fids)?;
        self.batch("删除", "/file/delete", bodies).await
    }

    async fn empty_trash(&self) -> Result<()> {
        for drive_id in self.all_drives() {
            let _: IgnoredAny = self.post("/v2/recyclebin/clear", json!({ "drive_id": drive_id })).await?;
        }
        Ok(())
    }

    async fn open_share(&self, share_id: &str, password: Option<&str>) -> Result<OpenedShare> {
        let token: ShareToken = self
            .post(
                "/v2/share_link/get_share_token",
                json!({ "share_id": share_id, "share_pwd": password.unwrap_or_default() }),
            )
            .await?;
        // 分享标题拿不到不影响浏览
        let info: Option<ShareInfo> = self
            .post("/adrive/v3/share_link/get_share_by_anonymous", json!({ "share_id": share_id }))
            .await
            .ok();
        let title = info.and_then(|i| i.share_name).filter(|n| !n.is_empty()).unwrap_or_else(|| share_id.to_owned());
        let session = ShareSession { share_id: share_id.to_owned(), token: token.share_token };
        Ok(OpenedShare { title, session: serde_json::to_string(&session)?, root: ROOT.to_owned() })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        let parent = if dir.is_empty() { ROOT } else { dir };
        let mut files = Vec::new();
        let mut marker = String::new();
        let mut pager = super::Pager::new();
        loop {
            let page: ListPage = self
                .post_with(
                    "/adrive/v2/file/list_by_share",
                    json!({
                        "share_id": s.share_id,
                        "parent_file_id": parent,
                        "limit": PAGE_SIZE,
                        "marker": marker,
                        "order_by": "name",
                        "order_direction": "ASC",
                    }),
                    Some(&s.token),
                )
                .await?;
            files.extend(page.items.into_iter().map(|item| {
                let is_dir = item.kind == "folder";
                DriveFile {
                    fid: item.file_id,
                    name: item.name,
                    is_dir,
                    size: if is_dir { None } else { item.size },
                    time: item.updated_at.as_deref().and_then(format_time),
                }
            }));
            match page.next_marker {
                Some(next) if !next.is_empty() => {
                    pager.advance(&next)?;
                    marker = next;
                }
                _ => break,
            }
        }
        Ok(files)
    }

    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        let (to_drive, to_parent) = self.folder_target(target_fid)?;
        let bodies = fids
            .iter()
            .map(|fid| {
                let body = json!({
                    "file_id": fid,
                    "share_id": s.share_id,
                    "auto_rename": true,
                    "to_parent_file_id": to_parent,
                    "to_drive_id": to_drive,
                });
                (fid.clone(), body)
            })
            .collect();
        self.batch_with("保存", "/file/copy", bodies, Some(&s.token)).await
    }

    /// 我创建的分享。adrive/v3/share/list 已实测 not exist：阿里把分享记录放在
    /// share_link 命名空间（v2 网页端是 /share/list），按候选顺序探测，
    /// 我创建的分享。已按网页版抓包校准（2026-11-29）：POST /adrive/v3/share_link/list，
    /// body 的 creator 是「用户 ID 字符串」（此前发布尔 true 被 Forbidden）；
    /// 用户 ID 从 access token 的 JWT payload（userId 字段）里解出；
    /// limit=20、order_by=browse_count 都照抄网页版，offset_token 翻页
    async fn list_my_shares(&self) -> Result<Vec<ShareRecord>> {
        let token = self.access_token().await?;
        let user_id = user_id_from_access_token(&token)
            .ok_or_else(|| AppError::Api("无法从登录态解析用户 ID（userId）".into()))?;
        let mut records = Vec::new();
        let mut offset = String::new();
        loop {
            super::check_page(records.len() / 20 + 1)?;
            let page: Value = self
                .post(
                    "/adrive/v3/share_link/list",
                    json!({
                        "creator": user_id,
                        "include_canceled": false,
                        "category": "file,album",
                        "limit": 20,
                        "offset_token": offset,
                        "order_by": "browse_count",
                        "order_direction": "DESC",
                    }),
                )
                .await?;
            let empty = Vec::new();
            let list = ["result", "shares", "items"]
                .iter()
                .find_map(|k| page.get(*k).and_then(Value::as_array))
                .unwrap_or(&empty);
            records.extend(list.iter().filter_map(parse_alipan_share));
            offset = page
                .get("next_offset_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if offset.is_empty() || list.is_empty() {
                break;
            }
        }
        Ok(records)
    }

    /// 取消分享。已按网页版抓包校准（2026-11-29）：取消包在 v4/batch 网关里，
    /// 子请求 POST /share_link/cancel {share_id}，一次一个
    async fn cancel_shares(&self, share_ids: &[String]) -> Result<()> {
        for share_id in share_ids {
            let _: Value = self
                .post(
                    "/adrive/v4/batch",
                    json!({
                        "requests": [{
                            "body": { "share_id": share_id },
                            "headers": { "Content-Type": "application/json" },
                            "id": share_id,
                            "method": "POST",
                            "url": "/share_link/cancel",
                        }],
                        "resource": "file",
                    }),
                )
                .await?;
        }
        Ok(())
    }

    /// 分享文件可以直接取下载地址，不用先保存到自己的网盘
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let link: ShareDownloadUrl = self
            .post_with(
                "/v2/file/get_share_link_download_url",
                json!({ "share_id": s.share_id, "file_id": fid, "expire_sec": DOWNLOAD_EXPIRE_SECS }),
                Some(&s.token),
            )
            .await?;
        let url = link
            .download_url
            .or(link.url)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到分享文件的下载地址".into()))?;
        public_url(&url)?;
        let link = DownloadLink { url, size: link.size, headers: vec![("Referer", REFERER.to_owned())] };
        Ok(ShareDownload { link, cleanup: None })
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        // 一个分享链接只能包含同一个 drive 里的文件
        let mut drive_id: Option<&str> = None;
        let mut file_ids = Vec::with_capacity(fids.len());
        for fid in fids {
            let (drive, file) = self.file_target(fid)?;
            if drive_id.is_some_and(|d| d != drive) {
                return Err(AppError::Invalid("备份盘和资源库的文件不能放在同一个分享里".into()));
            }
            drive_id = Some(drive);
            file_ids.push(file);
        }
        let drive_id = drive_id.ok_or_else(|| AppError::Invalid("请选择要分享的文件".into()))?;
        let expiration = options
            .expire_days
            .map(|days| (Utc::now() + TimeDelta::days(i64::from(days))).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            .unwrap_or_default();
        let created: ShareCreated = self
            .post(
                "/adrive/v2/share_link/create",
                json!({
                    "drive_id": drive_id,
                    "file_id_list": file_ids,
                    "share_pwd": options.password.clone().unwrap_or_default(),
                    "expiration": expiration,
                }),
            )
            .await?;
        if created.share_url.is_empty() {
            return Err(AppError::Api("没有拿到分享链接".into()));
        }
        Ok(ShareLink {
            url: created.share_url,
            password: Some(created.share_pwd).filter(|p| !p.is_empty()),
            expires_at: created.expiration.as_deref().filter(|e| !e.is_empty()).and_then(format_time),
            warning: None,
        })
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let (drive_id, parent_id) = self.folder_target(parent_fid)?;
        let meta = fs::metadata(src).await?;
        let local = LocalFile { path: src, size: meta.len(), mtime: modified_secs(&meta) };
        let previous = ctx.resume.clone().and_then(|v| serde_json::from_value::<UploadSession>(v).ok());
        let resumed = match previous {
            Some(session) if session.matches(drive_id, &local) => match self.uploaded_parts(&session).await {
                Ok(parts) => Some((session, parts)),
                // 上传会话过期等情况，从头再来
                Err(e) => {
                    eprintln!("[allpan] 无法续传，重新上传：{e}");
                    None
                }
            },
            _ => None,
        };
        let (session, uploaded, urls) = match resumed {
            Some((session, parts)) => (session, parts, HashMap::new()),
            None => match self.begin_upload(drive_id, parent_id, name, &local, &ctx).await? {
                Some((session, urls)) => (session, HashSet::new(), urls),
                // 秒传成功，不需要传输内容
                None => return Ok(()),
            },
        };
        self.upload_parts(src, &session, &uploaded, urls, &ctx).await?;
        let _: IgnoredAny = self
            .post(
                "/v2/file/complete",
                json!({ "drive_id": session.drive_id, "file_id": session.file_id, "upload_id": session.upload_id }),
            )
            .await?;
        Ok(())
    }
}

/// 从 access token（JWT）的 payload 里解出 userId——share_link/list 的
/// creator 参数要的是它（网页版请求里就是一个用户 ID 字符串）
fn user_id_from_access_token(access: &str) -> Option<String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let payload = access.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get("userId").and_then(Value::as_str).map(str::to_owned)
}

/// 分享条目防御式解析：字段名逐字段回退，解析不出的条目跳过
fn parse_alipan_share(entry: &Value) -> Option<ShareRecord> {    let share_id = ["share_id", "shareId", "id"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())?
        .to_owned();
    let title = ["share_name", "title", "name", "file_name"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .unwrap_or_default();
    let created = entry.get("created_at").and_then(Value::as_str).and_then(format_time);
    let password = ["share_pwd", "pwd", "pass_code"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(ShareRecord { share_id, title: title.to_owned(), url: String::new(), created, expire_days: None, password })
}

/// 批量移动 / 复制，每批最多 BATCH_SIZE 项
impl Alipan {
    async fn batch_transfer(&self, op: BatchOp, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let (to_drive, to_parent) = self.folder_target(target_fid)?;
        let mut items = Vec::with_capacity(fids.len());
        for fid in fids {
            let (drive_id, file_id) = self.file_target(fid)?;
            if drive_id == to_drive && file_id == to_parent {
                return Err(AppError::Invalid(format!("不能把文件夹{}到它自己里面", op.label())));
            }
            items.push((drive_id, file_id));
        }
        let bodies = items
            .into_iter()
            .map(|(drive_id, file_id)| {
                let mut body = json!({
                    "drive_id": drive_id,
                    "file_id": file_id,
                    "to_drive_id": to_drive,
                    "to_parent_file_id": to_parent,
                });
                if op == BatchOp::Copy {
                    body["auto_rename"] = json!(true);
                }
                (file_id.to_owned(), body)
            })
            .collect();
        self.batch(op.label(), op.url(), bodies).await
    }

    /// 通过批量接口对多项执行同一操作；部分失败时成功的那些已经生效，调用方需要重新拉取
    async fn batch(&self, label: &str, url: &str, bodies: Vec<(String, Value)>) -> Result<()> {
        self.batch_with(label, url, bodies, None).await
    }

    async fn batch_with(
        &self,
        label: &str,
        url: &str,
        bodies: Vec<(String, Value)>,
        share_token: Option<&str>,
    ) -> Result<()> {
        let mut failures = Vec::new();
        for chunk in bodies.chunks(BATCH_SIZE) {
            let requests: Vec<Value> = chunk
                .iter()
                .map(|(id, body)| {
                    json!({
                        "body": body,
                        "headers": { "Content-Type": "application/json" },
                        "id": id,
                        "method": "POST",
                        "url": url,
                    })
                })
                .collect();
            let result: BatchResult =
                self.post_with("/adrive/v4/batch", json!({ "requests": requests, "resource": "file" }), share_token).await?;
            failures.extend(
                result.responses.iter().filter(|r| !(200..300).contains(&r.status)).map(BatchResponse::message),
            );
        }
        if let Some(first) = failures.first() {
            return Err(AppError::Api(format!("{} 项{label}失败：{first}", failures.len())));
        }
        Ok(())
    }

    fn trash_bodies(&self, fids: &[String]) -> Result<Vec<(String, Value)>> {
        fids.iter()
            .map(|fid| {
                let (drive_id, file_id) = self.file_target(fid)?;
                Ok((file_id.to_owned(), json!({ "drive_id": drive_id, "file_id": file_id })))
            })
            .collect()
    }

    /// 备份盘和资源库（如果有）
    fn all_drives(&self) -> Vec<&str> {
        let mut drives = vec![self.backup_drive.as_str()];
        drives.extend(self.resource_drive.as_deref());
        drives
    }
}

/// 上传相关
impl Alipan {
    /// 返回 (fid, 是否已存在)；同名文件夹已存在时返回它的 fid
    async fn make_folder(&self, parent_fid: &str, name: &str) -> Result<(String, bool)> {
        let (drive_id, parent_id) = self.folder_target(parent_fid)?;
        let created: Created = self
            .post(
                "/adrive/v2/file/createWithFolders",
                json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent_id,
                    "name": name,
                    "type": "folder",
                    "check_name_mode": "refuse",
                }),
            )
            .await?;
        Ok((format!("{drive_id}:{}", created.file_id), created.exist))
    }

    /// 计算校验值并创建上传会话；None 表示秒传成功
    async fn begin_upload(
        &self,
        drive_id: &str,
        parent_id: &str,
        name: &str,
        local: &LocalFile<'_>,
        ctx: &UploadCtx,
    ) -> Result<Option<(UploadSession, HashMap<u32, String>)>> {
        let content_hash = hash_file(local, ctx).await?;
        let part_size = part_size_for(local.size);
        let parts = part_count(local.size, part_size);
        let token = self.access_token().await?;
        let proof_code = proof_code(local, &token).await?;
        let created: UploadCreated = self
            .post(
                "/adrive/v2/file/createWithFolders",
                json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent_id,
                    "name": name,
                    "type": "file",
                    "check_name_mode": "auto_rename",
                    "size": local.size,
                    "part_info_list": part_numbers(1, parts),
                    "content_hash_name": "sha1",
                    "content_hash": content_hash,
                    "proof_code": proof_code,
                    "proof_version": "v1",
                }),
            )
            .await?;
        if created.rapid_upload {
            return Ok(None);
        }
        let upload_id = created
            .upload_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到上传会话".into()))?;
        let session = UploadSession {
            drive_id: drive_id.to_owned(),
            file_id: created.file_id,
            upload_id,
            part_size,
            size: local.size,
            mtime: local.mtime,
        };
        (ctx.checkpoint)(Some(serde_json::to_value(&session)?));
        Ok(Some((session, collect_urls(created.part_info_list))))
    }

    /// 阿里云盘要求分片按顺序上传，这里逐片进行
    async fn upload_parts(
        &self,
        src: &Path,
        session: &UploadSession,
        uploaded: &HashSet<u32>,
        mut urls: HashMap<u32, String>,
        ctx: &UploadCtx,
    ) -> Result<()> {
        let parts = part_count(session.size, session.part_size);
        let len = |n: u32| part_len(session.size, session.part_size, n);
        let mut done: u64 = uploaded.iter().filter(|&&n| n <= parts).map(|&n| len(n)).sum();
        (ctx.progress)(UploadProgress::Uploading(done));
        let mut file = fs::File::open(src).await?;
        for n in 1..=parts {
            if uploaded.contains(&n) {
                continue;
            }
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let size = len(n);
            let mut buf = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(u64::from(n - 1) * session.part_size)).await?;
            file.read_exact(&mut buf).await?;
            self.put_part(session, n, parts, Bytes::from(buf), &mut urls, ctx).await?;
            done += size;
            (ctx.progress)(UploadProgress::Uploading(done));
        }
        Ok(())
    }

    async fn put_part(
        &self,
        session: &UploadSession,
        n: u32,
        parts: u32,
        body: Bytes,
        urls: &mut HashMap<u32, String>,
        ctx: &UploadCtx,
    ) -> Result<()> {
        let mut refreshed = false;
        loop {
            if !urls.contains_key(&n) {
                self.fetch_upload_urls(session, n, parts, urls).await?;
            }
            let url = urls.get(&n).cloned().ok_or_else(|| AppError::Api("没有拿到分片上传地址".into()))?;
            // 不能带 Content-Type，否则签名校验失败
            let request = self.http.put(&url).timeout(PART_TIMEOUT).body(body.clone());
            let response = tokio::select! {
                response = request.send() => response?,
                () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
            };
            let status = response.status();
            if status.is_success() {
                return Ok(());
            }
            let text = response.text().await.unwrap_or_default();
            if status == StatusCode::CONFLICT && text.contains("PartAlreadyExist") {
                return Ok(());
            }
            // 上传地址过期，重新获取一次
            if status == StatusCode::FORBIDDEN && !refreshed {
                refreshed = true;
                urls.clear();
                continue;
            }
            return Err(AppError::Api(format!("上传分片 {n} 失败（HTTP {status}）")));
        }
    }

    async fn fetch_upload_urls(
        &self,
        session: &UploadSession,
        from: u32,
        parts: u32,
        urls: &mut HashMap<u32, String>,
    ) -> Result<()> {
        let to = (from + URL_BATCH - 1).min(parts);
        let page: UploadUrls = self
            .post(
                "/v2/file/get_upload_url",
                json!({
                    "drive_id": session.drive_id,
                    "file_id": session.file_id,
                    "upload_id": session.upload_id,
                    "part_info_list": part_numbers(from, to),
                }),
            )
            .await?;
        urls.extend(collect_urls(page.part_info_list));
        Ok(())
    }

    async fn uploaded_parts(&self, session: &UploadSession) -> Result<HashSet<u32>> {
        let mut parts = HashSet::new();
        let mut marker: Option<Value> = None;
        loop {
            let mut body = json!({
                "drive_id": session.drive_id,
                "file_id": session.file_id,
                "upload_id": session.upload_id,
            });
            if let Some(m) = &marker {
                body["part_number_marker"] = m.clone();
            }
            let page: UploadedParts = self.post("/v2/file/list_uploaded_parts", body).await?;
            parts.extend(page.uploaded_parts.iter().map(|p| p.part_number));
            match page.next_part_number_marker {
                Some(next) if !is_empty_marker(&next) && marker.as_ref() != Some(&next) => marker = Some(next),
                _ => break,
            }
        }
        Ok(parts)
    }
}

#[derive(Clone, Copy)]
struct Headers<'a> {
    access_token: &'a str,
    device_id: &'a str,
    signature: &'a str,
    share_token: Option<&'a str>,
}

impl<'a> Headers<'a> {
    fn share(self, share_token: Option<&'a str>) -> Self {
        Self { share_token, ..self }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ApiError {
    #[serde(skip)]
    status: u16,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

impl ApiError {
    fn into_app_error(self) -> AppError {
        // 访问别人分享时的错误，不是自己的登录失效
        if let Some(message) = share_error(&self.code) {
            return AppError::Api(format!("{message}（{}）", self.code));
        }
        if self.status == 401 || self.code.contains("Token") {
            AppError::Auth(self.message)
        } else {
            AppError::Api(format!("{}（{}）", self.message, self.code))
        }
    }
}

/// 外层错误是网络或解析失败，内层是接口返回的业务错误（调用方据 code 决定是否重试）
async fn send<T: DeserializeOwned>(
    http: &Client,
    path: &str,
    body: &Value,
    headers: Headers<'_>,
) -> Result<Result<T, ApiError>> {
    // path 可以是完整地址（其他域名的接口），否则拼在 api 域名后面
    let url = if path.starts_with("https://") { path.to_owned() } else { format!("{API}{path}") };
    let mut request = http
        .post(&url)
        .bearer_auth(headers.access_token)
        .header("x-device-id", headers.device_id)
        .header("x-signature", headers.signature)
        .header(reqwest::header::REFERER, REFERER);
    if let Some(share_token) = headers.share_token {
        request = request.header("x-share-token", share_token);
    }
    let response = request.json(body).send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    if status.is_success() {
        // 回收站等接口成功时返回 204 空响应
        let data: &[u8] = if bytes.is_empty() { b"null" } else { &bytes };
        return Ok(Ok(serde_json::from_slice(data)?));
    }
    let mut err: ApiError = serde_json::from_slice(&bytes).unwrap_or_default();
    err.status = status.as_u16();
    if err.message.is_empty() {
        err.message = format!("HTTP {status}");
    }
    Ok(Err(err))
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
    user_id: String,
    default_drive_id: String,
}

async fn request_token(http: &Client, refresh_token: &str) -> Result<Token> {
    let response = http
        .post(AUTH_URL)
        .json(&json!({ "grant_type": "refresh_token", "refresh_token": refresh_token }))
        .send()
        .await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    if status.is_success() {
        return Ok(serde_json::from_slice(&bytes)?);
    }
    let err: ApiError = serde_json::from_slice(&bytes).unwrap_or_default();
    Err(AppError::Auth(if err.message.is_empty() {
        format!("Refresh Token 无效（HTTP {status}）")
    } else {
        err.message
    }))
}

async fn create_session(http: &Client, key: &SigningKey, refresh_token: &str, headers: Headers<'_>) -> Result<()> {
    let public_key = hex::encode(key.verifying_key().to_encoded_point(false).as_bytes());
    let body = json!({
        "deviceName": "AllPan",
        "modelName": "Desktop",
        "nonce": 0,
        "pubKey": public_key,
        "refreshToken": refresh_token,
    });
    let _: IgnoredAny = send(http, "/users/v1/users/device/create_session", &body, headers)
        .await?
        .map_err(ApiError::into_app_error)?;
    Ok(())
}

fn random_key() -> Result<SigningKey> {
    loop {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| AppError::Internal(format!("生成设备密钥失败：{e}")))?;
        // 超出曲线阶的随机数概率约 2^-128，重抽即可
        if let Ok(key) = SigningKey::from_slice(&bytes) {
            return Ok(key);
        }
    }
}

/// 签名内容为 "{appId}:{deviceId}:{userId}:{nonce}" 的 SHA-256，输出 r‖s‖v 的十六进制
fn sign(key: &SigningKey, device_id: &str, user_id: &str) -> Result<String> {
    let digest = Sha256::digest(format!("{SECP_APP_ID}:{device_id}:{user_id}:0"));
    let (signature, recovery_id) = key
        .sign_prehash_recoverable(&digest)
        .map_err(|e| AppError::Internal(format!("设备签名失败：{e}")))?;
    let mut bytes = signature.to_bytes().to_vec();
    bytes.push(recovery_id.to_byte());
    Ok(hex::encode(bytes))
}

#[derive(Deserialize)]
struct UserInfo {
    backup_drive_id: Option<String>,
    resource_drive_id: Option<String>,
}

#[derive(Deserialize)]
struct Capacity {
    drive_used_size: u64,
    drive_total_size: u64,
}

#[derive(Deserialize)]
struct ListPage {
    #[serde(default)]
    items: Vec<Item>,
    next_marker: Option<String>,
}

#[derive(Deserialize)]
struct Item {
    file_id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    size: Option<u64>,
    updated_at: Option<String>,
    /// 只有回收站列表里有
    trashed_at: Option<String>,
}

impl Item {
    fn into_file(self, drive_id: &str) -> DriveFile {
        let is_dir = self.kind == "folder";
        DriveFile {
            fid: format!("{drive_id}:{}", self.file_id),
            name: self.name,
            is_dir,
            size: if is_dir { None } else { self.size },
            time: self.updated_at.as_deref().and_then(format_time),
        }
    }
}

#[derive(Deserialize)]
struct Created {
    file_id: String,
    #[serde(default)]
    exist: bool,
}

/// RFC3986 非保留字符（A-Za-z0-9-_.~）以外的全部转义
const RFC3986_SET: &AsciiSet = &CONTROLS
    .add(b' ').add(b'!').add(b'"').add(b'#').add(b'$').add(b'%').add(b'&').add(b'\'').add(b'(')
    .add(b')').add(b'*').add(b'+').add(b',').add(b'/').add(b':').add(b';').add(b'<').add(b'=')
    .add(b'>').add(b'?').add(b'@').add(b'[').add(b'\\').add(b']').add(b'^').add(b'`').add(b'{')
    .add(b'|').add(b'}');

/// 下载链接的查询串编码变体：原样、全量 RFC3986 编码（OSS4 签名规范串的形式）、
/// 全量解码。接口签发的链接可能混合两种编码，而 CDN 重算签名按其中一种来
fn download_url_variants(url: &str) -> Vec<String> {
    let Some((base, query)) = url.split_once('?') else {
        return vec![url.to_owned()];
    };
    let pairs: Vec<(&str, &str)> = query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| part.split_once('=').unwrap_or((part, "")))
        .collect();
    let encode_all = pairs
        .iter()
        .map(|(key, value)| {
            // 先解码再统一按 RFC3986 编码：接口签发的链接是混合编码的
            let key = percent_decode_str(key).decode_utf8_lossy();
            let value = percent_decode_str(value).decode_utf8_lossy();
            format!(
                "{}={}",
                utf8_percent_encode(&key, RFC3986_SET),
                utf8_percent_encode(&value, RFC3986_SET)
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    // 解码后含 & 或 # 的参数会破坏查询串结构，这种情况下不提供解码变体
    let decodable = !pairs.iter().any(|(_, value)| {
        let decoded = percent_decode_str(value).decode_utf8_lossy();
        decoded.contains('&') || decoded.contains('#')
    });
    let mut variants = vec![url.to_owned(), format!("{base}?{encode_all}")];
    if decodable {
        let decode_all = pairs
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    percent_decode_str(key).decode_utf8_lossy(),
                    percent_decode_str(value).decode_utf8_lossy()
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        variants.push(format!("{base}?{decode_all}"));
    }
    variants.dedup();
    variants
}

#[derive(Deserialize)]
struct DownloadUrl {
    #[serde(default)]
    url: String,
    size: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchOp {
    Move,
    Copy,
}

impl BatchOp {
    fn label(self) -> &'static str {
        match self {
            Self::Move => "移动",
            Self::Copy => "复制",
        }
    }

    fn url(self) -> &'static str {
        match self {
            Self::Move => "/file/move",
            Self::Copy => "/file/copy",
        }
    }
}

#[derive(Deserialize)]
struct BatchResult {
    #[serde(default)]
    responses: Vec<BatchResponse>,
}

#[derive(Deserialize)]
struct BatchResponse {
    #[serde(default)]
    status: u16,
    #[serde(default)]
    body: Value,
}

impl BatchResponse {
    fn message(&self) -> String {
        self.body
            .get("message")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .map_or_else(|| format!("HTTP {}", self.status), str::to_owned)
    }
}

/// 分享访问凭据，前端原样传回；share_token 约两小时过期，过期后需要重新解析
#[derive(Serialize, Deserialize)]
struct ShareSession {
    share_id: String,
    token: String,
}

#[derive(Deserialize)]
struct ShareToken {
    share_token: String,
}

/// 地址可能在 download_url 或 url 里；大小不一定返回
#[derive(Deserialize)]
struct ShareDownloadUrl {
    download_url: Option<String>,
    url: Option<String>,
    size: Option<u64>,
}

#[derive(Deserialize)]
struct ShareInfo {
    share_name: Option<String>,
}

fn share_error(code: &str) -> Option<&'static str> {
    if code.contains("SharePwd") {
        Some("提取码错误或未填写")
    } else if code.contains("ShareToken") {
        Some("分享访问已过期，请重新解析链接")
    } else if code.contains("ShareLink") {
        Some(if code.contains("Cancelled") {
            "分享已被取消"
        } else if code.contains("Expired") {
            "分享已过期"
        } else if code.contains("Forbidden") {
            "分享已被封禁"
        } else {
            "分享不存在或已失效"
        })
    } else {
        None
    }
}

#[derive(Deserialize)]
struct ShareCreated {
    #[serde(default)]
    share_url: String,
    #[serde(default)]
    share_pwd: String,
    expiration: Option<String>,
}

struct LocalFile<'a> {
    path: &'a Path,
    size: u64,
    mtime: Option<u64>,
}

/// 续传信息，随传输队列保存；本地文件大小或修改时间变了就作废
#[derive(Serialize, Deserialize)]
struct UploadSession {
    drive_id: String,
    file_id: String,
    upload_id: String,
    part_size: u64,
    size: u64,
    mtime: Option<u64>,
}

impl UploadSession {
    fn matches(&self, drive_id: &str, local: &LocalFile<'_>) -> bool {
        self.drive_id == drive_id && self.size == local.size && self.mtime == local.mtime
    }
}

#[derive(Deserialize)]
struct UploadCreated {
    file_id: String,
    upload_id: Option<String>,
    #[serde(default)]
    rapid_upload: bool,
    #[serde(default)]
    part_info_list: Vec<PartInfo>,
}

#[derive(Deserialize)]
struct UploadUrls {
    #[serde(default)]
    part_info_list: Vec<PartInfo>,
}

#[derive(Deserialize)]
struct PartInfo {
    part_number: u32,
    upload_url: Option<String>,
}

#[derive(Deserialize)]
struct UploadedParts {
    #[serde(default)]
    uploaded_parts: Vec<UploadedPart>,
    next_part_number_marker: Option<Value>,
}

#[derive(Deserialize)]
struct UploadedPart {
    part_number: u32,
}

fn collect_urls(parts: Vec<PartInfo>) -> HashMap<u32, String> {
    parts.into_iter().filter_map(|p| p.upload_url.map(|url| (p.part_number, url))).collect()
}

fn part_numbers(from: u32, to: u32) -> Vec<Value> {
    (from..=to).map(|n| json!({ "part_number": n })).collect()
}

fn part_size_for(size: u64) -> u64 {
    PART_SIZE.max(size.div_ceil(MAX_PARTS).div_ceil(MB) * MB)
}

fn part_count(size: u64, part_size: u64) -> u32 {
    size.div_ceil(part_size).max(1) as u32
}

fn part_len(size: u64, part_size: u64, n: u32) -> u64 {
    size.saturating_sub(u64::from(n - 1) * part_size).min(part_size)
}

fn is_empty_marker(marker: &Value) -> bool {
    match marker {
        Value::Null => true,
        Value::String(s) => s.is_empty() || s == "0",
        Value::Number(n) => n.as_u64() == Some(0),
        _ => false,
    }
}

fn modified_secs(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// 整个文件的 SHA-1（大写十六进制），秒传要用
async fn hash_file(local: &LocalFile<'_>, ctx: &UploadCtx) -> Result<String> {
    let mut file = fs::File::open(local.path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; HASH_BUF];
    let (mut done, mut reported) = (0u64, 0u64);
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
        done += n as u64;
        if done - reported >= HASH_REPORT {
            (ctx.progress)(UploadProgress::Hashing(done));
            reported = done;
        }
    }
    if done != local.size {
        return Err(AppError::Invalid("文件在上传期间被修改，请重试".into()));
    }
    Ok(hex::encode_upper(hasher.finalize()))
}

/// 秒传校验：access token 的 MD5 取前 16 位对文件大小取模，从该位置读最多 8 个字节转 base64
async fn proof_code(local: &LocalFile<'_>, access_token: &str) -> Result<String> {
    if local.size == 0 {
        return Ok(String::new());
    }
    let digest = hex::encode(Md5::digest(access_token.as_bytes()));
    let seed = u64::from_str_radix(&digest[..16], 16)
        .map_err(|e| AppError::Internal(format!("计算校验码失败：{e}")))?;
    let start = seed % local.size;
    let end = (start + 8).min(local.size);
    let mut file = fs::File::open(local.path).await?;
    file.seek(SeekFrom::Start(start)).await?;
    let mut buf = vec![0u8; (end - start) as usize];
    file.read_exact(&mut buf).await?;
    Ok(STANDARD.encode(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_url_variants_cover_encodings() {
        // 混合编码的链接（credential 裸 /、callback 尾部 %3D）：三种变体覆盖
        // 服务端重算签名可能采用的编码形式
        let url = "https://cn-beijing-data.aliyundrive.net/x/y?ap=abc&callback=eyJkYXRhIn0%3D&x-oss-credential=STS.NY2/20261127&x-oss-signature-version=OSS4-HMAC-SHA256";
        let variants = download_url_variants(url);
        assert_eq!(variants.len(), 3);
        assert_eq!(variants[0], url); // 原样
        // 全量 RFC3986：裸 / 转义为 %2F，%3D 保持
        assert!(variants[1].contains("x-oss-credential=STS.NY2%2F20261127"));
        assert!(variants[1].contains("callback=eyJkYXRhIn0%3D"));
        // 全量解码：裸 / 原样，%3D 解码为 =
        assert!(variants[2].contains("x-oss-credential=STS.NY2/20261127"));
        assert!(variants[2].contains("callback=eyJkYXRhIn0="));
        // 已是统一编码的链接会去重成两种（原样 = 全量编码）
        let encoded = "https://h/x?callback=eyJkYXRhIn0%3D&x-oss-credential=STS.NY2%2F20261127";
        assert_eq!(download_url_variants(encoded).len(), 2);
        // 无查询串的原样返回
        let plain = download_url_variants("https://host/file");
        assert_eq!(plain, vec!["https://host/file".to_owned()]);
    }

    #[test]
    fn part_layout() {
        assert_eq!(part_count(0, PART_SIZE), 1);
        assert_eq!(part_len(0, PART_SIZE, 1), 0);
        assert_eq!(part_count(25 * MB, PART_SIZE), 3);
        assert_eq!(part_len(25 * MB, PART_SIZE, 3), 5 * MB);
        // 200 GB 超过 10000 × 10 MB，分片要放大
        let size = 200 * 1024 * MB;
        let part = part_size_for(size);
        assert!(part > PART_SIZE && u64::from(part_count(size, part)) <= MAX_PARTS);
    }
}
