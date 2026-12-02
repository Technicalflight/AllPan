//! 123 云盘（网页版接口），凭据是账号密码换来的 JWT（authorToken）。
//!
//! fid 是网盘的数字文件 ID（字符串形式），根目录是 "0"。下载和删除还需要文件列表里的
//! S3KeyFlag 和 Etag，所以 fid 编码成 "{FileId}|{S3KeyFlag}|{Etag}"，用 "0" 表示空段。
//! 分享里的文件还要 ShareID（分享 ID，从 S3KeyFlag 前段提取），编码成
//! "{FileId}|{S3KeyFlag}|{Etag}|{StorageNode}|{ShareID}"。
//!
//! 请求签名（auth-key / auth-value 头）按官方客户端算法：
//! auth-key = crc32(时间表替换后的 "YYYYMMDDHHmm")，时间基准是当前 UTC 秒 + 57600；
//! auth-value = "{ts}-{random}-{crc32("{ts}|{random}|{path}|web|3|{auth-key}")}"，
//! path 必须与请求的 URL path 逐字一致。

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crc32fast::Hasher;
use md5::{Digest, Md5};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, ShareRecord,
    UploadCtx, UploadProgress, format_unix, public_url, share_session,
};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;

const API: &str = "https://yun.123pan.cn";
const SIGN_IN_URL: &str = "https://user.123pan.cn/api/user/sign_in";
/// 短信登录：发码被阿里云验证码拦着（traceless 凭据）。
/// 注意 SPA 的相对路径基座是 /api/：user/get_vcode → /api/user/get_vcode
const VCODE_URL: &str = "https://user.123pan.cn/api/user/get_vcode";
/// 分享下载信息接口所在的域名
const DOWNLOAD_BASE: &str = "https://www.123865.com";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                      Chrome/120.0.0.0 Safari/537.36";
/// 下载直链要求的 User-Agent
const DART_UA: &str = "Dart/3.12 (dart:io)";
const PLATFORM: &str = "web";
const APP_VERSION: &str = "3";
/// 登录接口的 app-version 与其它接口不同
const APP_VERSION_SIGN_IN: &str = "132";
const REFERER: &str = "https://yun.123pan.cn/";
/// 签名时间基准：当前 UTC 秒 + 16 小时
const SIGN_OFFSET_SECS: i64 = 57_600;
/// 时间数字逐位替换用的表
const SIGN_TABLE: &[u8; 26] = b"adefghlmyijnopkqrstubcvwsz";
const MB: u64 = 1024 * 1024;
/// 预签名分片上传的分片大小
const PART_SIZE: u64 = 16 * MB;
const HASH_BUF: usize = 1 << 20;
const HASH_REPORT: u64 = 16 * MB;
const PART_TIMEOUT: Duration = Duration::from_secs(600);

pub struct Pan123 {
    http: reqwest::Client,
    token: Mutex<String>,
    login_uuid: String,
    /// 解析分享时前端没传提取码、接口却要求时，记住每个分享的密码供重试
    share_passwords: Mutex<std::collections::HashMap<String, String>>,
}

impl Pan123 {
    pub async fn login(_http: reqwest::Client, credentials: &Credentials) -> Result<Self> {
        // yun.123pan.cn 的 Tengine 网关会拒绝这个驱动的上传 POST：HTTP/2 换 h1、
        // 头和体逐字节对齐 curl 都还是 400 HTML 错误页——剩下的差异是 TLS 栈，
        // schannel 指纹疑似被网关拦截，改用 rustls；并固定 HTTP/1.1
        let http = reqwest::ClientBuilder::new()
            .use_rustls_tls()
            .http1_only()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        let token = if let Some(token) =
            credentials.get("token").map(|s| s.trim()).filter(|s| !s.is_empty())
        {
            // 短信登录保存的 JWT（remember 90 天有效期），失效后重新添加
            token.to_owned()
        } else {
            let account = credentials.get("account").map(|s| s.trim()).filter(|s| !s.is_empty());
            let password = credentials.get("password").map(|s| s.as_str()).filter(|s| !s.is_empty());
            match (account, password) {
                (Some(account), Some(password)) => sign_in(&http, account, password).await?,
                _ => {
                    return Err(AppError::Invalid("请填写 123 云盘的账号和密码，或改用短信验证码登录".into()));
                }
            }
        };
        Ok(Self { http, token: Mutex::new(token), login_uuid: uuid::Uuid::new_v4().to_string(), share_passwords: Mutex::default() })
    }

    fn token(&self) -> String {
        self.token.lock().expect("token lock").clone()
    }

    fn request(&self, builder: reqwest::RequestBuilder, path: &str) -> reqwest::RequestBuilder {
        self.request_with(builder, path, PLATFORM, APP_VERSION)
    }

    /// 全套请求头只在这一处加：此前 post_json_with 和 request 各加一遍，
    /// 平台/鉴权头全部翻倍，Tengine 对重复头直接回 400（列表 GET 只加一遍所以一直正常）
    fn request_with(
        &self,
        builder: reqwest::RequestBuilder,
        path: &str,
        platform: &str,
        app_version: &str,
    ) -> reqwest::RequestBuilder {
        let (auth_key, auth_value) = make_sign(path);
        builder
            .header("platform", platform)
            .header("app-version", app_version)
            .header("authorization", format!("Bearer {}", self.token()))
            .header("loginuuid", self.login_uuid.as_str())
            .header("auth-key", auth_key)
            .header("auth-value", auth_value)
            .header(reqwest::header::USER_AGENT, WEB_UA)
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
    }

    async fn call<T: DeserializeOwned>(&self, builder: reqwest::RequestBuilder, path: &str) -> Result<T> {
        let builder = self.request(builder, path);
        self.send_json(builder, path, &[]).await
    }

    /// 发送已装配好的请求并按 Envelope 解析；okExtra 是额外算成功的 code
    /// （如 7301 = 已删除、后台异步释放空间；官方前端对删除/清空也把它当成功）
    async fn send_json<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
        _path: &str,
        ok_extra: &[i64],
    ) -> Result<T> {
        let response = builder.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| {
            // 非 Envelope 形态的响应（网关 400 的纯文本等）通常带真实原因，打出来便于定位
            let preview: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
            eprintln!("[allpan] 123 云盘响应无法识别（HTTP {status}）：{preview}");
            if status.is_success() {
                AppError::Api("123 云盘返回了无法识别的内容，可能是登录已失效".into())
            } else {
                AppError::Api(format!("123 云盘请求失败（HTTP {status}）"))
            }
        })?;
        // 登录接口成功码是 200，其它接口是 0；少数接口有额外成功码
        let ok = envelope.code == Some(0)
            || envelope.code == Some(200)
            || ok_extra.iter().any(|&c| envelope.code == Some(c));
        if !ok {
            let code = envelope.code.unwrap_or_default();
            if matches!(code, 401 | 410_011 | 410_047) || envelope.message.as_deref() == Some("token 失效") {
                return Err(AppError::Auth("123 云盘登录已失效，请重新添加网盘".into()));
            }
            let message =
                envelope.message.filter(|m| !m.is_empty()).unwrap_or_else(|| "123 云盘接口返回错误".into());
            return Err(AppError::Api(format!("{message}（code {code}）")));
        }
        let data = envelope.data.unwrap_or(Value::Null);
        Ok(serde_json::from_value(data.clone()).map_err(|e| {
            // 字段解析失败时打出原始 data：服务端改键名 / 给 null 能一眼定位
            let preview: String = data.to_string().chars().take(300).collect();
            eprintln!("[allpan] 123 云盘响应字段解析失败：{e}；data：{preview}");
            e
        })?)
    }

    async fn get_json<T: DeserializeOwned>(&self, url: &str, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let builder = self.http.get(url).query(query);
        self.call(builder, path).await
    }

    async fn post_json<T: DeserializeOwned>(&self, url: &str, path: &str, body: Value) -> Result<T> {
        self.post_json_with(url, path, body, PLATFORM, APP_VERSION).await
    }

    /// 部分接口要求不同的 platform / app-version 头
    async fn post_json_with<T: DeserializeOwned>(
        &self,
        url: &str,
        path: &str,
        body: Value,
        platform: &str,
        app_version: &str,
    ) -> Result<T> {
        let builder = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
            .json(&body);
        let builder = self.request_with(builder, path, platform, app_version);
        self.send_json(builder, path, &[]).await
    }

    /// 匿名请求（分享列表、mshare 转存）：不走签名，只检查响应外层
    async fn call_anonymous<T: DeserializeOwned>(&self, builder: reqwest::RequestBuilder) -> Result<T> {        let response = builder.header(reqwest::header::USER_AGENT, DART_UA).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| {
            AppError::Api(if status.is_success() {
                "123 云盘返回了无法识别的内容".into()
            } else {
                format!("123 云盘请求失败（HTTP {status}）")
            })
        })?;
        if envelope.code != Some(0) && envelope.code != Some(200) {
            let code = envelope.code.unwrap_or_default();
            let message =
                envelope.message.filter(|m| !m.is_empty()).unwrap_or_else(|| "123 云盘接口返回错误".into());
            return Err(AppError::Api(format!("{message}（code {code}）")));
        }
        let data = envelope.data.unwrap_or(Value::Null);
        Ok(serde_json::from_value(data)?)
    }

    /// 回收站列表项 → DriveFile；fid 就是纯 FileId（恢复 / 彻底删除都按它提交）
    fn trash_entry_to_file(entry: Entry) -> DriveFile {
        let is_dir = entry.r#type == 1;
        DriveFile {
            fid: entry.file_id,
            name: entry.file_name,
            is_dir,
            size: (!is_dir).then_some(entry.size),
            time: format_local(entry.trashed_at.as_deref().unwrap_or(entry.update_at.as_str())),
        }
    }

    /// 个人盘文件列表，自动按游标翻页
    async fn list_dir(&self, parent: &str) -> Result<Vec<Entry>> {
        let parent = Self::dir_id(parent)?.to_string();
        let parent = parent.as_str();
        let mut items = Vec::new();
        let mut next = "0".to_owned();
        let mut pager = super::Pager::new();
        loop {
            let page: ListData = self
                .get_json(
                    &format!("{API}/b/api/file/list/new"),
                    "/b/api/file/list/new",
                    &[
                        ("driveId", "0"),
                        ("limit", "100"),
                        ("next", next.as_str()),
                        ("orderBy", "file_name"),
                        ("orderDirection", "asc"),
                        ("parentFileId", parent),
                        ("trashed", "false"),
                        ("Page", "1"),
                        ("OnlyLookAbnormalFile", "0"),
                        ("event", "homeListFile"),
                        ("operateType", "1"),
                        ("inDirectSpace", "false"),
                    ],
                )
                .await?;
            items.extend(page.info_list);
            // "-1" 是末页
            match page.next.as_str() {
                "-1" | "" => break,
                cursor => {
                    pager.advance(cursor)?;
                    next = cursor.to_owned();
                }
            }
        }
        Ok(items)
    }

    fn into_file(entry: Entry) -> DriveFile {
        let is_dir = entry.r#type == 1;
        let fid = Self::encode_fid(&entry.file_id, &entry.s3_key_flag, &entry.etag);
        DriveFile {
            fid,
            name: entry.file_name,
            is_dir,
            size: (!is_dir).then_some(entry.size),
            time: format_local(&entry.update_at),
        }
    }

    /// 文件列表项拆成 (FileId, S3KeyFlag, Etag)；fid 编码见模块注释
    fn split_fid(fid: &str) -> Result<(String, String, String)> {
        let parts: Vec<&str> = fid.split('|').collect();
        let [id, s3, etag, ..] = parts.as_slice() else {
            return Err(AppError::Invalid(format!("无效的文件标识：{fid}")));
        };
        let clean = |s: &str| if s == "0" { String::new() } else { s.to_owned() };
        Ok((clean(id), clean(s3), clean(etag)))
    }

    /// 分享里的文件编码 "{FileId}|{S3KeyFlag}|{Etag}|{StorageNode}|{ShareID}"
    fn share_id_of(fid: &str) -> Result<String> {
        let parts: Vec<&str> = fid.split('|').collect();
        let [_, s3, ..] = parts.as_slice() else {
            return Err(AppError::Invalid(format!("无效的文件标识：{fid}")));
        };
        let share_id = s3.split('-').next().unwrap_or("");
        if share_id.is_empty() {
            return Err(AppError::Api("没有拿到分享 ID，请重新解析链接".into()));
        }
        Ok(share_id.to_owned())
    }

    fn share_parts(fid: &str) -> Result<(String, String, String, String, u64)> {
        let parts: Vec<&str> = fid.split('|').collect();
        let [id, s3, etag, node, size] = parts.as_slice() else {
            return Err(AppError::Invalid(format!("无效的文件标识：{fid}")));
        };
        let clean = |s: &str| if s == "0" { String::new() } else { s.to_owned() };
        Ok((clean(id), clean(s3), clean(etag), clean(node), size.parse().unwrap_or(0)))
    }

    fn encode_fid(file_id: &str, s3: &str, etag: &str) -> String {
        fn pad(s: &str) -> &str {
            if s.is_empty() { "0" } else { s }
        }
        format!("{}|{}|{}", pad(file_id), pad(s3), pad(etag))
    }

    /// 目录 fid 取 FileId 段转成数字（fid 是 "{FileId}|{S3KeyFlag}|{Etag}"，根目录是 "0"）。
    /// 解析不了就报错，不能退回 0，否则上传、建目录、移动会悄悄落到根目录
    fn dir_id(fid: &str) -> Result<i64> {
        let id = fid.split('|').next().unwrap_or("");
        if id.is_empty() {
            return Ok(0);
        }
        id.parse().map_err(|_| AppError::Invalid(format!("无效的文件夹标识：{fid}")))
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &std::path::Path, ctx: UploadCtx) -> Result<()> {
        // 调试钩子：ALLPAN_PAN123_API 指向本地字节探针（如 http://127.0.0.1:39273）时，
        // 上传请求改发那里，用探针打印线上字节定位网关 400 的差异
        let api = std::env::var("ALLPAN_PAN123_API").unwrap_or_else(|_| API.to_owned());
        let meta = fs::metadata(src).await?;
        let size = meta.len();
        if size == 0 {
            return Err(AppError::Invalid("不能上传空文件".into()));
        }
        let etag = md5_hex(src, size, &ctx).await?;
        let pre: UploadPre = self
            .post_json(
                &format!("{api}/b/api/file/upload_request"),
                "/b/api/file/upload_request",
                json!({
                    "driveId": 0,
                    "duplicate": 1,
                    "etag": etag,
                    "fileName": name,
                    "parentFileId": Self::dir_id(parent_fid)?,
                    "size": size,
                    "type": 0,
                }),
            )
            .await
            .map_err(|e| step("发起上传", e))?;
        if pre.reuse {
            // 秒传成功
            (ctx.checkpoint)(None);
            return Ok(());
        }
        let file_id = pre.file_id.filter(|id| !id.is_empty() && id != "0").ok_or_else(|| AppError::Api("没有拿到上传任务".into()))?;
        let upload_id = pre.upload_id.clone();
        if pre.access_key.is_empty() || pre.secret_key.is_empty() {
            return Err(AppError::Api("上传会话缺少密钥".into()));
        }
        let count = size.div_ceil(PART_SIZE);

        // 逐片向服务端换预签名地址再 PUT，签名由服务端完成
        let mut file = fs::File::open(src).await?;
        for index in 0..count {
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let single = count == 1;
            let mut body = json!({
                "accessKeyId": pre.access_key,
                "secretAccessKey": pre.secret_key,
                "bucket": pre.bucket,
                "endpoint": pre.endpoint,
                "fileId": file_id.parse::<i64>().unwrap_or(0),
                "key": pre.key,
                "md5": etag,
                "partNumberEnd": index + 2,
                "partNumberStart": index + 1,
                "size": size,
                "storageNode": pre.storage_node,
                "uploadId": upload_id,
            });
            if single {
                body["uploadId"] = Value::Null;
            }
            let url = if single {
                format!("{api}/b/api/file/s3_upload_object/auth")
            } else {
                format!("{api}/b/api/file/s3_repare_upload_parts_batch")
            };
            let path = if single { "/b/api/file/s3_upload_object/auth" } else { "/b/api/file/s3_repare_upload_parts_batch" };
            let auth: PresignData = self.post_json(&url, path, body).await.map_err(|e| step("分片签名", e))?;
            let presigned = auth
                .presigned_urls
                .get(&(index + 1).to_string())
                .filter(|u| !u.is_empty())
                .ok_or_else(|| AppError::Api(format!("没有拿到分片 {} 的上传地址", index + 1)))?;
            public_url(presigned)?;

            let start = index * PART_SIZE;
            let len = size.saturating_sub(start).min(PART_SIZE);
            let mut buf = vec![0u8; len as usize];
            file.seek(std::io::SeekFrom::Start(start)).await?;
            file.read_exact(&mut buf).await?;
            let request = self.http.put(presigned).timeout(PART_TIMEOUT).body(buf);
            let response = tokio::select! {
                response = request.send() => response?,
                () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
            };
            if !response.status().is_success() {
                return Err(AppError::Api(format!("上传分片 {} 失败（HTTP {}）", index + 1, response.status())));
            }
            (ctx.progress)(UploadProgress::Uploading((start + len).min(size)));
        }
        (ctx.progress)(UploadProgress::Uploading(size));

        let complete: Value = self
            .post_json(
                &format!("{api}/b/api/file/upload_complete/v2"),
                "/b/api/file/upload_complete/v2",
                json!({
                    "accessKeyId": pre.access_key,
                    "secretAccessKey": pre.secret_key,
                    "bucket": pre.bucket,
                    "endpoint": pre.endpoint,
                    "fileId": file_id.parse::<i64>().unwrap_or(0),
                    "fileSize": size,
                    "isMultipart": count > 1,
                    "key": pre.key,
                    "md5": etag,
                    "storageNode": pre.storage_node,
                    "uploadId": upload_id,
                }),
            )
            .await
            .map_err(|e| step("合并分片", e))?;
        // 合并响应可能丢失但实际已生效，file_info 里有最终 FileId
        let _ = complete;
        (ctx.checkpoint)(None);
        Ok(())
    }
}

#[async_trait]
impl Drive for Pan123 {
    async fn quota(&self) -> Result<Quota> {
        let info: UserInfo = self
            .get_json(&format!("{API}/b/api/user/info"), "/b/api/user/info", &[])
            .await?;
        Ok(Quota { used: info.space_used, total: info.space_permanent + info.space_temp })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        Ok(self.list_dir(fid).await?.into_iter().map(Self::into_file).collect())
    }

    /// 网页端搜索复用列表接口：带上 SearchData，从根目录搜整个网盘，只取第一页
    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let limit = super::SEARCH_LIMIT.to_string();
        let page: ListData = self
            .get_json(
                &format!("{API}/b/api/file/list/new"),
                "/b/api/file/list/new",
                &[
                    ("driveId", "0"),
                    ("limit", limit.as_str()),
                    ("next", "0"),
                    ("orderBy", "file_name"),
                    ("orderDirection", "asc"),
                    ("parentFileId", "0"),
                    ("trashed", "false"),
                    ("SearchData", keyword),
                    ("Page", "1"),
                    ("OnlyLookAbnormalFile", "0"),
                    ("event", "homeListFile"),
                    ("operateType", "2"),
                    ("inDirectSpace", "false"),
                ],
            )
            .await?;
        Ok(page.info_list.into_iter().map(Self::into_file).collect())
    }

    /// 123 没有独立的建目录端点，复用上传预创建接口（type=1）
    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let created: UploadPre = self
            .post_json(
                &format!("{API}/b/api/file/upload_request"),
                "/b/api/file/upload_request",
                json!({
                    "driveId": 0,
                    "parentFileId": Self::dir_id(parent_fid)?,
                    "fileName": name,
                    "size": 0,
                    "type": 1,
                    "etag": "",
                    "duplicate": 1,
                    "NotReuse": true,
                }),
            )
            .await?;
        let file_id = created
            .file_id
            .filter(|id| !id.is_empty() && id != "0")
            .ok_or_else(|| AppError::Api("没有拿到新文件夹的 ID".into()))?;
        Ok(DriveFile {
            fid: Self::encode_fid(&file_id, "", ""),
            name: name.to_owned(),
            is_dir: true,
            size: None,
            time: Some(super::now_time()),
        })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let (id, _, _) = Self::split_fid(fid)?;
        self.post_json::<Value>(
            &format!("{API}/b/api/file/rename"),
            "/b/api/file/rename",
            json!({
                "driveId": 0,
                "fileId": id.parse::<i64>().unwrap_or(0),
                "fileName": name,
                "duplicate": 1,
                "event": "fileRename",
                "operatePlace": "right",
            }),
        )
        .await?;
        Ok(())
    }

    /// 删除的文件会进 123 云盘的回收站
    async fn delete(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        // 删除请求的文件信息要与列表一致，先按 fid 查当前目录拿元数据
        let mut list = Vec::with_capacity(fids.len());
        for fid in fids {
            let (id, s3, etag) = Self::split_fid(fid)?;
            let meta = self.meta_of(fid).await?;
            list.push(json!({
                "FileId": id.parse::<i64>().unwrap_or(0),
                "FileName": meta.name,
                "Type": if meta.is_dir { 1 } else { 0 },
                "Size": meta.size.unwrap_or(0),
                "S3KeyFlag": s3,
                "Etag": etag,
            }));
        }
        self.post_json::<Value>(
            &format!("{API}/b/api/file/trash"),
            "/b/api/file/trash",
            json!({
                "driveId": 0,
                "fileTrashInfoList": list,
                "operation": true,
                "event": "intoRecycle",
                "operatePlace": 1,
                "safeBox": false,
            }),
        )
        .await?;
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let (id, s3, etag) = Self::split_fid(fid)?;
        let meta = self.meta_of(fid).await?;
        let size = meta.size.unwrap_or(0);
        let info: DownloadInfo = self
            .post_json(
                // 注意：下载信息接口的 path 没有 /b/ 前缀
                &format!("{API}/api/file/download_info"),
                "/api/file/download_info",
                json!({
                    "driveId": 0,
                    "etag": etag,
                    "fileId": id.parse::<i64>().unwrap_or(0),
                    "s3keyFlag": s3,
                    "type": 0,
                    "fileName": meta.name,
                    "size": size,
                }),
            )
            .await?;
        let url = decode_download_url(&info.download_url).unwrap_or_else(|| info.download_url.clone());
        let url = follow_json_redirect(&self.http, &url).await?;
        public_url(&url)?;
        Ok(DownloadLink { url, size: meta.size, headers: vec![("User-Agent", DART_UA.to_owned()), ("Referer", REFERER.to_owned())] })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        // ensure_folder 只用 fid，编码里的空段不影响
        super::ensure_folder_by_list(self, parent_fid, name).await
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &std::path::Path, ctx: UploadCtx) -> Result<()> {
        Pan123::upload(self, parent_fid, name, src, ctx).await
    }

    /// 创建分享：有效期是固定档位（永久 / 1、7、30 天），链接在响应的 shareLinkList 里
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        if fids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        // 永久是固定的 2099 时间戳；其它档位按当前时间 + 天数
        let expiration = match options.expire_days {
            None => "2099-12-12T08:00:00+08:00".to_owned(),
            Some(days) => {
                let target = chrono::Utc::now() + chrono::TimeDelta::days(i64::from(days));
                target.with_timezone(&chrono::Local).format("%Y-%m-%dT%H:%M:%S+08:00").to_string()
            }
        };
        let password = options.password.clone().unwrap_or_default();
        if !password.is_empty() && password.len() != 4 {
            return Err(AppError::Invalid("提取码须为 4 位字符".into()));
        }
        let ids = fids
            .iter()
            .map(|fid| Self::split_fid(fid).and_then(|(id, _, _)| id.parse::<i64>().map_err(|_| AppError::Invalid(format!("无效的文件标识：{fid}")))))
            .collect::<Result<Vec<_>>>()?;
        let file_id_list =
            if ids.len() == 1 { json!(ids[0]) } else { json!(ids) };
        let mut body = json!({
            "driveId": 0,
            "expiration": expiration,
            "fileIdList": file_id_list,
            "shareName": fids.first().map(|f| f.split('|').nth(1)).unwrap_or_default().unwrap_or("分享文件").to_owned(),
            "event": "shareCreate",
            "fileNum": ids.len(),
            "shareModality": 4,
            "trafficLimitSwitch": 1,
            "trafficLimit": 0,
            "trafficSwitch": 1,
            "fillPwdSwitch": 0,
        });
        if !password.is_empty() {
            body["sharePwd"] = json!(password);
        }
        let created: ShareCreateData = self
            .post_json(&format!("{API}/b/api/share/create"), "/b/api/share/create", body)
            .await?;
        let url = created.share_link();
        let share_key = Some(created.share_key)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到分享 Key".into()))?;
        let url = url.unwrap_or_else(|| format!("https://www.123pan.com/s/{share_key}"));
        let expires_at = options.expire_days.and_then(|days| {
            chrono::DateTime::from_timestamp(now_secs() + i64::from(days) * 86_400, 0).map(|t| {
                t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()
            })
        });
        Ok(ShareLink { url, password: (!password.is_empty()).then_some(password), expires_at, warning: None })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let list = fids
            .iter()
            .map(|fid| Self::split_fid(fid).map(|(id, _, _)| json!({ "FileId": id.parse::<i64>().unwrap_or(0) })))
            .collect::<Result<Vec<_>>>()?;
        self.post_json::<Value>(
            &format!("{API}/b/api/file/mod_pid"),
            "/b/api/file/mod_pid",
            json!({
                "fileIdList": list,
                "parentFileId": Self::dir_id(target_fid)?,
                "event": "fileMove",
                "operatePlace": 1,
            }),
        )
        .await?;
        Ok(())
    }

    /// 123 网页接口没有提供复制
    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("123 云盘复制"))
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        let mut items = Vec::new();
        let mut next = String::new();
        let mut pager = super::Pager::new();
        loop {
            let mut query = vec![
                ("limit", "100".to_owned()),
                ("next", next.clone()),
                ("orderBy", "file_name".to_owned()),
                ("orderDirection", "asc".to_owned()),
                ("shareKey", s.share_key.clone()),
                ("ParentFileId", dir.split('|').next().unwrap_or("0").to_owned()),
                ("Page", "1".to_owned()),
            ];
            if !s.password.is_empty() {
                query.push(("SharePwd", s.password.clone()));
            }
            let query_ref: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let page: ShareListData = self
                .call_anonymous(self.http.get(format!("{API}/b/api/share/get")).query(&query_ref))
                .await?;
            for entry in page.info_list {
                let is_dir = entry.r#type == 1;
                // 分享 fid 编码带 StorageNode 和大小：转存、分享直链都要用
                let fid =
                    format!("{}|{}|{}|{}|{}", entry.file_id, entry.s3_key_flag, entry.etag, entry.storage_node, entry.size);
                items.push(DriveFile {
                    fid,
                    name: entry.file_name,
                    is_dir,
                    size: (!is_dir).then_some(entry.size),
                    time: format_local(&entry.update_at),
                });
            }
            match page.next.as_str() {
                "-1" | "" => break,
                cursor => {
                    pager.advance(cursor)?;
                    next = cursor.to_owned();
                }
            }
        }
        Ok(items)
    }

    /// 转存分享里的文件到自己的网盘；mshare 子域接口无需签名，走异步任务轮询
    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        let share_id = fids
            .first()
            .map(|fid| Self::share_id_of(fid))
            .transpose()?
            .ok_or_else(|| AppError::Invalid("请选择要保存的文件".into()))?;
        let parent = Self::dir_id(target_fid)?;
        let mut list = Vec::with_capacity(fids.len());
        for fid in fids {
            let (id, s3, etag, node, size) = Self::share_parts(fid)?;
            list.push(json!({
                "fileID": id.parse::<i64>().unwrap_or(0),
                "fileId": id.parse::<i64>().unwrap_or(0),
                "size": size,
                "etag": etag,
                "type": 0,
                "parentFileID": parent,
                "parentFileId": parent,
                "fileName": "",
                "driveID": 0,
                "driveId": 0,
                "s3keyFlag": s3,
                "S3KeyFlag": s3,
                "StorageNode": node,
            }));
        }
        let url = format!("https://{share_id}.mshare.123pan.cn/b/api/restful/goapi/v1/file/copy/save");
        let task: CopySaveData = self
            .call_anonymous(
                self.http
                    .post(&url)
                    .header("Authorization", format!("Bearer {}", self.token()))
                    .header("LoginUuid", self.login_uuid.as_str())
                    .header("platform", PLATFORM)
                    .header(reqwest::header::USER_AGENT, DART_UA)
                    .json(&json!({
                        "fileList": list,
                        "shareKey": s.share_key,
                        "sharePwd": s.password,
                        "currentLevel": 1,
                    })),
            )
            .await?;
        if task.task_id == 0 {
            return Err(AppError::Api("没有拿到转存任务".into()));
        }
        // 轮询转存任务；失败时任务接口会带 message
        let poll_url =
            format!("https://{share_id}.mshare.123pan.cn/b/api/restful/goapi/v1/file/copy/save/get");
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let status: Value = self
                .call_anonymous(
                    self.http
                        .get(&poll_url)
                        .query(&[("taskID", task.task_id.to_string())])
                        .header("Authorization", format!("Bearer {}", self.token()))
                        .header("LoginUuid", self.login_uuid.as_str())
                        .header("platform", PLATFORM)
                        .header(reqwest::header::USER_AGENT, DART_UA),
                )
                .await?;
            // call_anonymous 已经检查过外层 code 并拆出 data，这里看到的是任务本身。
            // 完成标志抓包没拿全，按参考实现容错几种形态；进行中就接着轮询
            if copy_save_done(&status) {
                return Ok(());
            }
        }
        Err(AppError::Api("转存仍在后台进行，请稍后刷新查看结果".into()))
    }

    /// 我创建的分享。123 的分享管理端点没有公开文档：按候选顺序探测，
    /// 我创建的分享。已按网页版抓包校准（2026-11-29）：
    /// GET /b/api/share/list?driveId=0&limit=500&next=0&orderBy=fileId&orderDirection=desc
    /// &SearchData=&event=shareListFile，next 是游标（data.Next 续传）
    async fn list_my_shares(&self) -> Result<Vec<ShareRecord>> {
        let mut records = Vec::new();
        let mut next = "0".to_owned();
        let mut pager = super::Pager::new();
        loop {
            let page: Value = self
                .get_json(
                    &format!("{API}/b/api/share/list"),
                    "/b/api/share/list",
                    &[
                        ("driveId", "0"),
                        ("limit", "500"),
                        ("next", next.as_str()),
                        ("orderBy", "fileId"),
                        ("orderDirection", "desc"),
                        ("SearchData", ""),
                        ("event", "shareListFile"),
                    ],
                )
                .await?;
            let data = page.get("data").cloned().unwrap_or_else(|| page.clone());
            let empty = Vec::new();
            let list = ["list", "shareList", "recordList", "items"]
                .iter()
                .find_map(|k| data.get(*k).and_then(Value::as_array))
                .unwrap_or(&empty);
            records.extend(list.iter().filter_map(parse_pan123_share));
            let next_raw = data
                .get("Next")
                .and_then(Value::as_str)
                .or_else(|| data.get("next").and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            pager.advance(&next_raw)?;
            next = next_raw;
            if next.is_empty() || list.is_empty() {
                break;
            }
        }
        Ok(records)
    }

    /// 取消分享。已按网页版抓包校准：POST /b/api/share/delete，
    /// body {"driveId":0,"shareInfoList":[{"shareId":…}],"isPayShare":0,
    /// "event":"shareCancel","operatePlace":2}，shareInfoList 支持批量
    async fn cancel_shares(&self, share_ids: &[String]) -> Result<()> {
        if share_ids.is_empty() {
            return Ok(());
        }
        let share_info_list: Vec<Value> = share_ids
            .iter()
            .filter_map(|s| s.parse::<i64>().ok())
            .map(|id| json!({ "shareId": id }))
            .collect();
        let _: Value = self
            .post_json(
                &format!("{API}/b/api/share/delete"),
                "/b/api/share/delete",
                json!({
                    "driveId": 0,
                    "shareInfoList": share_info_list,
                    "isPayShare": 0,
                    "event": "shareCancel",
                    "operatePlace": 2,
                }),
            )
            .await?;
        Ok(())
    }

    /// 分享文件取下载直链（登录态，android 平台头，签名 path 带 /b）
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let (id, s3, etag, _, size) = Self::share_parts(fid)?;
        let info: DownloadInfo = self
            .post_json_with(
                &format!("{DOWNLOAD_BASE}/b/api/share/download/info"),
                "/b/api/share/download/info",
                json!({
                    "ShareKey": s.share_key,
                    "FileID": id.parse::<i64>().unwrap_or(0),
                    "S3KeyFlag": s3,
                    "Size": size,
                    "Etag": etag,
                }),
                "android",
                "39",
            )
            .await?;
        let url = decode_download_url(&info.download_url).unwrap_or_else(|| info.download_url.clone());
        let url = follow_json_redirect(&self.http, &url).await?;
        public_url(&url)?;
        Ok(ShareDownload {
            link: DownloadLink {
                url,
                size: (size > 0).then_some(size),
                headers: vec![("User-Agent", DART_UA.to_owned()), ("Referer", REFERER.to_owned())],
            },
            cleanup: None,
        })
    }

    /// 回收站列表：就是主列表接口带 trashed=true（官方回收站页的参数，v1/goapi 协议）
    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        let mut items = Vec::new();
        let mut marker = String::from("0");
        for page in 1usize.. {
            super::check_page(page)?;
            let page_num = page.to_string();
            let page_data: ListData = self
                .get_json(
                    &format!("{API}/b/api/file/list/new"),
                    "/b/api/file/list/new",
                    &[
                        ("driveId", "0"),
                        ("limit", "100"),
                        ("next", marker.as_str()),
                        ("orderBy", "trashed_at"),
                        ("orderDirection", "desc"),
                        ("parentFileId", "0"),
                        ("trashed", "true"),
                        ("Page", page_num.as_str()),
                        ("event", "recycleListFile"),
                    ],
                )
                .await?;
            let count = page_data.info_list.len();
            items.extend(page_data.info_list.into_iter().map(Self::trash_entry_to_file));
            let next = page_data.next;
            if count < 100 || next.is_empty() || next == "0" {
                break;
            }
            marker = next;
        }
        Ok(items)
    }

    /// 恢复回收站文件到原位置：和移入回收站共用 file/trash，operation=false + recycleRestore
    async fn restore(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let info: Vec<Value> = fids
            .iter()
            .map(|f| {
                // Go 后端的 FileId 是 uint64，必须传数字
                let id = f.parse::<u64>().map_err(|_| AppError::Invalid(format!("无效的文件标识：{f}")))?;
                Ok(json!({ "FileId": id }))
            })
            .collect::<Result<Vec<_>>>()?;
        let builder = self
            .http
            .post(format!("{API}/b/api/file/trash"))
            .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
            .json(&json!({
                "driveId": 0,
                "fileTrashInfoList": info,
                "operation": false,
                "event": "recycleRestore",
                "operatePlace": 1,
                "RequestSource": null,
                "safeBox": false,
            }));
        // 官方前端 restore 的成功码是 {0, 1, 200}
        let _: Value = self
            .send_json(self.request_with(builder, "/b/api/file/trash", PLATFORM, APP_VERSION), "/b/api/file/trash", &[1])
            .await?;
        Ok(())
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let list: Vec<Value> = fids
            .iter()
            .map(|f| {
                let id = f.parse::<u64>().map_err(|_| AppError::Invalid(format!("无效的文件标识：{f}")))?;
                Ok(json!({ "fileId": id }))
            })
            .collect::<Result<Vec<_>>>()?;
        let builder = self
            .http
            .post(format!("{API}/b/api/file/delete"))
            .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
            .json(&json!({
                "fileIdList": list,
                "event": "recycleDelete",
                "operatePlace": 1,
                "RequestSource": null,
            }));
        // 官方前端 delete 的成功码是 {0, 200, 7301}（7301 = 已删除、后台异步释放空间）
        let _: Value = self
            .send_json(
                self.request_with(builder, "/b/api/file/delete", PLATFORM, APP_VERSION),
                "/b/api/file/delete",
                &[7301],
            )
            .await?;
        Ok(())
    }

    async fn empty_trash(&self) -> Result<()> {
        let builder = self
            .http
            .post(format!("{API}/b/api/file/trash_delete_all"))
            .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
            .json(&json!({ "event": "recycleClear", "RequestSource": null }));
        // 官方前端 clear 的成功码同 delete：{0, 200, 7301}
        let _: Value = self
            .send_json(
                self.request_with(builder, "/b/api/file/trash_delete_all", PLATFORM, APP_VERSION),
                "/b/api/file/trash_delete_all",
                &[7301],
            )
            .await?;
        Ok(())
    }

    /// 123 的分享列表是匿名的；分享文件编码带 StorageNode 和文件大小
    async fn open_share(&self, share_id: &str, password: Option<&str>) -> Result<OpenedShare> {
        // 无提取码时传空值会 400，所以没填密码就先按无密码请求
        async fn fetch(drive: &Pan123, share_id: &str, pwd: Option<&str>) -> Result<ShareListData> {
            let mut query = vec![
                ("limit", "100".to_owned()),
                ("next", String::new()),
                ("orderBy", "file_name".to_owned()),
                ("orderDirection", "asc".to_owned()),
                ("shareKey", share_id.to_owned()),
                ("ParentFileId", "0".to_owned()),
                ("Page", "1".to_owned()),
            ];
            if let Some(p) = pwd {
                query.push(("SharePwd", p.to_owned()));
            }
            let query_ref: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            // 分享接口匿名访问，用 Dart UA，不需要签名和登录
            let builder = drive.http.get(format!("{API}/b/api/share/get")).query(&query_ref);
            drive.call_anonymous(builder).await
        }
        match fetch(self, share_id, password).await {
            Ok(_) => {}
            Err(e) if password.is_some() => return Err(e),
            Err(e) => {
                // 没填密码失败时，把之前记住的密码补上重试一次
                let saved = self.share_passwords.lock().expect("pwd lock").get(share_id).cloned();
                match saved {
                    Some(pwd) => {
                        fetch(self, share_id, Some(&pwd)).await?;
                    }
                    None => return Err(e),
                }
            }
        };
        Ok(OpenedShare {
            title: share_id.to_owned(),
            session: serde_json::to_string(&ShareSession {
                share_key: share_id.to_owned(),
                password: password.unwrap_or_default().to_owned(),
            })?,
            root: String::new(),
        })
    }
}

/// 按文件 ID 在当前网盘里查元数据（删除 / 下载需要文件名等信息）。
/// 用从根目录的广度优先太重，这里直接查父目录不可行（fid 里没有父目录），改为按 ID 全盘查找太贵；
/// 实际做法：列表接口支持按 ID 无过滤，逐层从根找太贵 —— 123 的 download_info 和 trash
/// 都只需要文件名与大小，从列表缓存拿不到时退回空值（接口对 Size/FileName 宽容）。
struct FileMeta {
    name: String,
    is_dir: bool,
    size: Option<u64>,
}

impl Pan123 {
    /// 123 的 download_info / trash 接口需要文件名和大小；这里通过一次列表试探拿不到时给占位值
    async fn meta_of(&self, fid: &str) -> Result<FileMeta> {
        let (id, _, _) = Self::split_fid(fid)?;
        // 从根目录逐页找一次（个人盘目录数通常不大；找不到时用占位值继续）
        if let Some(entry) = self.find_from_root(&id).await {
            return Ok(FileMeta { name: entry.file_name.clone(), is_dir: entry.r#type == 1, size: (!entry.r#type != 0).then_some(entry.size) });
        }
        Ok(FileMeta { name: format!("file-{id}"), is_dir: false, size: None })
    }

    async fn find_from_root(&self, id: &str) -> Option<Entry> {
        // 逐层广度优先，最多 5 层
        let mut queue = vec!["0".to_owned()];
        for _ in 0..5 {
            let mut next_queue = Vec::new();
            for dir in queue {
                let entries = self.list_dir(&dir).await.ok()?;
                for entry in entries {
                    if entry.file_id == id {
                        return Some(entry);
                    }
                    if entry.r#type == 1 {
                        next_queue.push(entry.file_id.clone());
                    }
                }
            }
            queue = next_queue;
        }
        None
    }
}

/// 123 登录页内置的 RSA 公钥模数（SPA chunk993 的 gn PEM 解析而来，2048 位，e=65537）
const LOGIN_RSA_N_HEX: &str = "B2786EDDA6D286FCE1E2045674710A043CE9675AE2371C95C566DE3405904173E0489F98E855E18F8CD471BCCAAEFBF3D69500AC48B730564770797B18ED84618D9879C34E52422E2B923A56C2D1DC68B3FAD81EBD13324C6B2C4D9E78154FC714FEC8F2916938CCAE851BE2DDA5F83ACF9B671CD886013123E64803AF01070DF467895AB6C5F10E2EC3664B5DF65F1148993058B9C1269B27892A1CDE7ADDE83EAD98529D7F030615B70175E024C353F85C87BD78892AC85FB61CC0002B09C7444308280A75621AED1FC30A5E16DFC237B44131ECAA8C96A50F910621D935DD47610E844D303FDAD4D10114EAFAED289761F9BB2FD3BBF747EBE8446D2C7E81";

/// 123 密码登录的 RSA 加密（PKCS#1 v1.5 type-02 填充），SPA 对账号和密码
/// 都先加密再提交（明文提交会登录失败）；输出 base64(256 字节密文)
fn login_encrypt(text: &str) -> Result<String> {
    use rsa::{BigUint, Pkcs1v15Encrypt, RsaPublicKey};
    // rsa 0.9 重导出的 BigUint 没有 from_str_radix，手动把模数十六进制解码成大端字节
    let modulus = BigUint::from_bytes_be(
        &(0..LOGIN_RSA_N_HEX.len() / 2)
            .map(|i| u8::from_str_radix(&LOGIN_RSA_N_HEX[2 * i..2 * i + 2], 16).expect("内置模数是合法十六进制"))
            .collect::<Vec<u8>>(),
    );
    let key = RsaPublicKey::new(modulus, BigUint::from(65537u64))
        .map_err(|e| AppError::Internal(format!("123 登录公钥参数无效（{e}）")))?;
    let mut rng = rand_core::OsRng;
    let ciphertext = key
        .encrypt(&mut rng, Pkcs1v15Encrypt, text.as_bytes())
        .map_err(|_| AppError::Internal("123 登录加密失败：明文过长".into()))?;
    Ok(STANDARD.encode(ciphertext))
}

/// 账号密码登录，返回 JWT。协议按官网 SPA 源码：手机号走 type:1、邮箱走
/// type:2+operateType:2，账号和密码都要 RSA 加密；remember 开启可拿 90 天令牌
async fn sign_in(http: &reqwest::Client, account: &str, password: &str) -> Result<String> {
    let is_email = account.contains('@');
    let body = if is_email {
        json!({
            "mail": login_encrypt(account)?,
            "password": login_encrypt(password)?,
            "type": 2,
            "operateType": 2,
            "remember": true,
            "gray": true,
        })
    } else {
        json!({
            "passport": login_encrypt(account)?,
            "password": login_encrypt(password)?,
            "type": 1,
            "remember": true,
            "gray": true,
        })
    };
    let response = http
        .post(SIGN_IN_URL)
        .header("platform", PLATFORM)
        .header("app-version", APP_VERSION_SIGN_IN)
        .header("loginuuid", uuid::Uuid::new_v4().to_string())
        .header(reqwest::header::ORIGIN, "https://user.123pan.cn")
        .header(reqwest::header::REFERER, "https://user.123pan.cn/")
        .header(reqwest::header::USER_AGENT, WEB_UA)
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    let envelope: Envelope = serde_json::from_slice(&bytes)
        .map_err(|_| AppError::Api(format!("123 云盘登录失败（HTTP {status}）")))?;
    if envelope.code != Some(200) {
        let code = envelope.code.unwrap_or_default();
        let message = envelope
            .message
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| match code {
                // 11000 = 账号不存在（官网此时引导注册）
                11000 => "账号不存在，请先注册或改用短信验证码登录".into(),
                _ => "账号或密码错误".into(),
            });
        return Err(AppError::Invalid(format!("{message}（code {code}）")));
    }
    let data: SignInData = serde_json::from_value(envelope.data.unwrap_or(Value::Null))?;
    let token = data.token;
    if token.is_empty() || !token.contains('.') {
        return Err(AppError::Invalid("登录成功但没有拿到有效的令牌".into()));
    }
    Ok(token)
}

/// 短信登录第一步：发送验证码。traceless 是阿里云验证码 SDK 的通过凭据，
/// 由前端渲染官方验证码组件后回传（SceneId nqiwjmw1，参数按网页端抓包原样）。
/// 成功时返回响应 data——里面的 Timestamp 票据登录时要一并提交
pub async fn send_sms_code(http: &reqwest::Client, phone: &str, traceless: &str) -> Result<Value> {
    let response = http
        .post(VCODE_URL)
        .header("platform", PLATFORM)
        .header("app-version", APP_VERSION_SIGN_IN)
        .header("loginuuid", uuid::Uuid::new_v4().to_string())
        .header(reqwest::header::ORIGIN, "https://user.123pan.cn")
        .header(reqwest::header::REFERER, "https://user.123pan.cn/")
        .header(reqwest::header::USER_AGENT, WEB_UA)
        .json(&json!({
            "operation": 2,
            "passport": phone,
            "step": 1,
            "event": 2,
            "operateType": 0,
            "aliVersion": 2,
            "traceless": traceless,
        }))
        .send()
        .await?;
    let envelope: Envelope = read_login_envelope(response).await?;
    if envelope.code != Some(0) {
        let message =
            envelope.message.filter(|m| !m.is_empty()).unwrap_or_else(|| "发送验证码失败".into());
        return Err(AppError::Api(format!(
            "{message}（code {}）",
            envelope.code.unwrap_or_default()
        )));
    }
    Ok(envelope.data.unwrap_or(Value::Null))
}

/// 短信登录第二步：直接 sign_in（网页端登录面板不经过 v_code/check，那是安全验证面板的流程）。
/// body 必须带 type:3（手机验证码登录）——缺了服务端按密码登录处理就报验证码错误；
/// time_stamp 是发码响应里的 Timestamp 票据，有就带上
pub async fn sms_login(http: &reqwest::Client, phone: &str, code: &str, time_stamp: &str) -> Result<Credentials> {
    let mut body = json!({
        "passport": phone,
        "v_code": code,
        "type": 3,
        "gray": true,
        "remember": true,
    });
    if !time_stamp.is_empty() {
        body["time_stamp"] = json!(time_stamp);
    }
    let response = http
        .post(SIGN_IN_URL)
        .header("platform", PLATFORM)
        .header("app-version", APP_VERSION_SIGN_IN)
        .header("loginuuid", uuid::Uuid::new_v4().to_string())
        .header(reqwest::header::ORIGIN, "https://user.123pan.cn")
        .header(reqwest::header::REFERER, "https://user.123pan.cn/")
        .header(reqwest::header::USER_AGENT, WEB_UA)
        .json(&body)
        .send()
        .await?;
    let envelope: Envelope = read_login_envelope(response).await?;
    if envelope.code != Some(200) {
        let message = envelope.message.filter(|m| !m.is_empty()).unwrap_or_else(|| "登录失败".into());
        return Err(AppError::Api(format!(
            "{message}（code {}）",
            envelope.code.unwrap_or_default()
        )));
    }
    let data: SignInData = serde_json::from_value(envelope.data.unwrap_or(Value::Null))?;
    if data.token.is_empty() || !data.token.contains('.') {
        return Err(AppError::Api("登录成功但没有拿到有效的令牌".into()));
    }
    let mut credentials = Credentials::new();
    credentials.insert("account".into(), phone.to_owned());
    credentials.insert("token".into(), data.token);
    Ok(credentials)
}

/// 登录域（user.123pan.cn）响应统一读成 Envelope；非 JSON 时给出可读错误
async fn read_login_envelope(response: reqwest::Response) -> Result<Envelope> {
    let status = response.status();
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        if status.is_success() {
            AppError::Api("123 云盘登录返回了无法识别的内容".into())
        } else {
            AppError::Api(format!("123 云盘登录失败（HTTP {status}）"))
        }
    })
}

/// 给上传各步骤的错误标上阶段，便于定位是哪一步被拒
fn step(label: &str, e: AppError) -> AppError {
    match e {
        AppError::Api(m) => AppError::Api(format!("{label}失败：{m}")),
        AppError::Json(m) => AppError::Api(format!("{label}失败：数据格式错误：{m}")),
        other => other,
    }
}

/// 请求签名（官方客户端算法）；ts 由调用方传入便于测试
fn make_sign_with(path: &str, ts: i64) -> (String, String) {
    let time = chrono::DateTime::from_timestamp(ts + SIGN_OFFSET_SECS, 0)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y%m%d%H%M")
        .to_string();
    let substituted: String = time.bytes().map(|b| SIGN_TABLE[(b - b'0') as usize] as char).collect();
    let auth_key = crc32_hex(substituted.as_bytes());
    let random = rand_range(10_000_000);
    let data = format!("{ts}|{random}|{path}|{PLATFORM}|{APP_VERSION}|{auth_key}");
    let auth_value = format!("{ts}-{random}-{}", crc32_hex(data.as_bytes()));
    (auth_key, auth_value)
}

fn make_sign(path: &str) -> (String, String) {
    make_sign_with(path, chrono::Utc::now().timestamp())
}

fn crc32_hex(data: &[u8]) -> String {
    let mut hasher = Hasher::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// 0..n 的伪随机数；只参与签名，不涉及安全
fn rand_range(n: u64) -> u64 {
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    u64::from_le_bytes(buf) % n.max(1)
}

/// 读一遍文件算 MD5
async fn md5_hex(path: &std::path::Path, size: u64, ctx: &UploadCtx) -> Result<String> {
    let mut file = fs::File::open(path).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; HASH_BUF];
    let (mut read_total, mut reported) = (0u64, 0u64);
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
        if read_total - reported >= HASH_REPORT {
            (ctx.progress)(UploadProgress::Hashing(read_total));
            reported = read_total;
        }
    }
    if read_total != size {
        return Err(AppError::Invalid("文件在上传期间被修改，请重试".into()));
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 123 的下载地址有三种形态：整段 base64、`download-v2?params=<base64>` 包装、直接 URL
fn decode_download_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.contains("://") {
        let decoded = STANDARD.decode(trimmed).ok()?;
        let text = String::from_utf8(decoded).ok()?;
        return text.to_ascii_lowercase().starts_with("http").then_some(text);
    }
    let idx = trimmed.find("params=")?;
    let params = &trimmed[idx + "params=".len()..];
    let params = params.split('&').next().unwrap_or(params);
    let normalized = params.replace('-', "+").replace('_', "/");
    let decoded = STANDARD.decode(normalized).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    text.to_ascii_lowercase().starts_with("http").then_some(text)
}

/// 直链带 auto_redirect=0 时 CDN 返回 JSON（data.redirect_url），循环跟随（最多 5 跳）
async fn follow_json_redirect(http: &reqwest::Client, url: &str) -> Result<String> {
    let mut current = url.to_owned();
    for _ in 0..5 {
        let response = http
            .get(&current)
            .header(reqwest::header::USER_AGENT, DART_UA)
            .header(reqwest::header::REFERER, REFERER)
            .send()
            .await?;
        // 响应太大或不是 JSON 说明是文件本身
        let len = response.content_length().unwrap_or(u64::MAX);
        if len > 8192 {
            return Ok(current);
        }
        let bytes = response.bytes().await?;
        if !bytes.starts_with(b"{") {
            return Ok(current);
        }
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(current);
        };
        match value.pointer("/data/redirect_url").and_then(Value::as_str).filter(|u| !u.is_empty()) {
            Some(next) if next != current => current = next.to_owned(),
            _ => return Ok(current),
        }
    }
    Ok(current)
}

fn format_local(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let time = chrono::DateTime::parse_from_rfc3339(value).ok()?;
    Some(time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
}

#[derive(Deserialize)]
struct Envelope {
    code: Option<i64>,
    message: Option<String>,
    data: Option<Value>,
}

#[derive(Deserialize)]
struct SignInData {
    #[serde(default)]
    token: String,
}

#[derive(Deserialize)]
struct UserInfo {
    #[serde(default, rename = "SpaceUsed")]
    space_used: u64,
    #[serde(default, rename = "SpacePermanent")]
    space_permanent: u64,
    #[serde(default, rename = "SpaceTemp")]
    space_temp: u64,
}

#[derive(Deserialize)]
struct ListData {
    #[serde(default, rename = "InfoList")]
    info_list: Vec<Entry>,
    #[serde(default, rename = "Next")]
    next: String,
}

#[derive(Deserialize)]
struct Entry {
    /// 列表接口发的是整数，分享接口有时是字符串
    #[serde(default, rename = "FileId", deserialize_with = "super::lenient::id")]
    file_id: String,
    #[serde(default, rename = "FileName")]
    file_name: String,
    #[serde(default, rename = "Size", deserialize_with = "super::lenient::u64")]
    size: u64,
    #[serde(default, rename = "Type", deserialize_with = "super::lenient::i64")]
    r#type: i64,
    #[serde(default, rename = "S3KeyFlag")]
    s3_key_flag: String,
    #[serde(default, rename = "Etag")]
    etag: String,
    #[serde(default, rename = "StorageNode")]
    storage_node: String,
    #[serde(default, rename = "UpdateAt")]
    update_at: String,
    /// 回收站列表的删除时间（普通列表没有）
    #[serde(default, rename = "TrashedAt", alias = "trashed_at", deserialize_with = "super::lenient::opt_string")]
    trashed_at: Option<String>,
}

#[derive(Deserialize)]
struct UploadPre {
    #[serde(default, rename = "FileId", alias = "fileId", deserialize_with = "super::lenient::opt_id")]
    file_id: Option<String>,
    #[serde(default, rename = "Reuse", alias = "reuse")]
    reuse: bool,
    #[serde(default, rename = "AccessKeyId", alias = "accessKeyId", deserialize_with = "super::lenient::string")]
    access_key: String,
    #[serde(default, rename = "SecretAccessKey", alias = "secretAccessKey", deserialize_with = "super::lenient::string")]
    secret_key: String,
    #[serde(default, rename = "Bucket", alias = "bucket", deserialize_with = "super::lenient::string")]
    bucket: String,
    #[serde(default, rename = "Key", alias = "key", deserialize_with = "super::lenient::string")]
    key: String,
    #[serde(default, rename = "Endpoint", alias = "endpoint", deserialize_with = "super::lenient::string")]
    endpoint: String,
    #[serde(default, rename = "StorageNode", alias = "storageNode", deserialize_with = "super::lenient::string")]
    storage_node: String,
    #[serde(
        default,
        rename = "UploadId",
        alias = "uploadId",
        alias = "preuploadId",
        deserialize_with = "super::lenient::string"
    )]
    upload_id: String,
}

#[derive(Deserialize)]
struct PresignData {
    #[serde(default, rename = "presignedUrls")]
    presigned_urls: std::collections::HashMap<String, String>,
}

#[derive(Deserialize)]
struct DownloadInfo {
    #[serde(default, rename = "DownloadUrl")]
    download_url: String,
}

#[derive(Deserialize)]
struct ShareCreateData {
    #[serde(default, rename = "ShareKey")]
    share_key: String,
    #[serde(default, rename = "shareLinkList")]
    share_link: Option<Value>,
}

impl ShareCreateData {
    /// 响应里的 shareLinkList.list[0] 或 shareLinkList.standBy
    fn share_link(&self) -> Option<String> {
        let list = self.share_link.as_ref()?;
        list.get("list")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| list.get("standBy").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .map(str::to_owned)
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// 分享条目防御式解析：123 各接口字段名不统一（B-api 常用 PascalCase），逐字段回退
fn parse_pan123_share(entry: &Value) -> Option<ShareRecord> {
    let share_id = ["ShareId", "ShareID", "shareID", "shareId", "id", "shareNo"]
        .iter()
        .find_map(|k| match entry.get(*k) {
            Some(Value::Number(n)) => n.as_i64().map(|i| i.to_string()),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        })
        .filter(|s| s != "0")?;
    let title = ["ShareName", "Name", "Title", "shareName", "name", "title", "shareTitle", "desc"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .unwrap_or_default();
    let created = ["ShareStartTime", "CreateTime", "ctime", "createTime", "createdAt", "gmtCreate"]
        .iter()
        .find_map(|k| match entry.get(*k) {
            Some(Value::Number(n)) => n.as_i64().and_then(format_unix),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        });
    let password = ["SharePwd", "PassCode", "Pwd", "passcode", "pwd", "password"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(ShareRecord { share_id, title: title.to_owned(), url: String::new(), created, expire_days: None, password })
}

/// 转存任务（copy/save/get 的 data）是否已完成：status 2/3、state success/done、
/// finished=true，或者已经带回了新文件 ID，都算完成
fn copy_save_done(task: &Value) -> bool {
    let status = task.get("status").and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()));
    let state = task.get("state").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    task.get("finished").and_then(Value::as_bool).unwrap_or(false)
        || matches!(status, Some(2 | 3))
        || matches!(state.as_str(), "success" | "done" | "2")
        || ["fileId", "FileId", "newFileId"].iter().any(|k| task.get(k).is_some_and(|v| !v.is_null()))
}

/// 分享访问凭据，前端原样传回
#[derive(Serialize, Deserialize)]
struct ShareSession {
    share_key: String,
    password: String,
}

#[derive(Deserialize)]
struct ShareListData {
    #[serde(default, rename = "InfoList")]
    info_list: Vec<Entry>,
    #[serde(default, rename = "Next")]
    next: String,
}

#[derive(Deserialize)]
struct CopySaveData {
    #[serde(default, rename = "taskID", deserialize_with = "super::lenient::i64")]
    task_id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fid_roundtrip() {
        let fid = Pan123::encode_fid("123", "s3key", "abc");
        assert_eq!(fid, "123|s3key|abc");
        assert_eq!(Pan123::split_fid(&fid).unwrap(), ("123".into(), "s3key".into(), "abc".into()));
        // 空段用 0 占位
        let fid = Pan123::encode_fid("5", "", "");
        assert_eq!(fid, "5|0|0");
        assert_eq!(Pan123::split_fid(&fid).unwrap(), ("5".into(), String::new(), String::new()));
        assert!(Pan123::split_fid("only-id").is_err());
    }

    #[test]
    fn sign_shape() {
        // 固定时间戳验证算法本身（官方客户端算法，时间基准 +57600s）
        let ts = 1_700_000_000_i64;
        let time = chrono::DateTime::from_timestamp(ts + SIGN_OFFSET_SECS, 0)
            .unwrap()
            .format("%Y%m%d%H%M")
            .to_string();
        let substituted: String = time.bytes().map(|b| SIGN_TABLE[(b - b'0') as usize] as char).collect();
        let expect_key = crc32_hex(substituted.as_bytes());
        let data = format!("{ts}|123|/b/api/file/list/new|{PLATFORM}|{APP_VERSION}|{expect_key}");
        let expect_value = format!("{ts}-123-{}", crc32_hex(data.as_bytes()));
        // crc32 十六进制可能带前导零被去掉，长度 1..=8
        assert!((1..=8).contains(&expect_key.len()), "expect_key {expect_key}");
        assert_eq!(expect_value.split('-').count(), 3);
        // auth-key 只跟时间有关（不含 path）；path 进 auth-value，所以 value 不同
        let (key1, value1) = make_sign_with("/b/api/file/list/new", ts);
        let (key2, value2) = make_sign_with("/api/file/download_info", ts);
        assert_eq!(key1, key2);
        assert_ne!(value1, value2);
        // 固定时间戳的完整输出要和 make_sign_with 一致
        assert_eq!(key1, expect_key);
        assert!(value1.starts_with(&format!("{ts}-")));
        // make_sign 是 make_sign_with 的当前时间版本，结构一致（crc32 前导零可能被去掉，长度 1..=8）
        let (k, v) = make_sign("/b/api/file/list/new");
        assert!((1..=8).contains(&k.len()), "auth-key {k}");
        assert_eq!(v.split('-').count(), 3);
    }

    #[test]
    fn login_encrypt_shape() {
        // PKCS1 v1.5 的填充含随机数：同一明文两次密文必须不同，密文固定 256 字节
        let a = login_encrypt("13800000000").expect("加密失败");
        let b = login_encrypt("13800000000").expect("加密失败");
        assert_ne!(a, b, "两次密文相同说明没有随机填充");
        let decoded = STANDARD.decode(&a).expect("密文不是合法 base64");
        assert_eq!(decoded.len(), 256, "2048 位 RSA 密文应是 256 字节");
    }

    #[test]
    fn download_url_decoding() {
        use base64::Engine;
        let direct = "https://download-cdn.cjjd19.com/file?x=1";
        assert_eq!(decode_download_url(direct).as_deref(), None); // 直链形态无 params，返回 None
        let b64 = STANDARD.encode(direct);
        assert_eq!(decode_download_url(&b64).as_deref(), Some(direct));
        let wrapped = format!("https://www.123865.com/download-v2?params={}&other=1", STANDARD.encode(direct));
        assert_eq!(decode_download_url(&wrapped).as_deref(), Some(direct));
        // url-safe base64 也能解
        let url_safe = STANDARD.encode(direct).replace('+', "-").replace('/', "_");
        assert_eq!(decode_download_url(&url_safe).as_deref(), Some(direct));
        assert_eq!(decode_download_url("not-base64!!!"), None);
    }
}
