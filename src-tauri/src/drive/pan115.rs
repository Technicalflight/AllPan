//! 115 网盘（网页版接口），凭据是登录 115.com 后的 Cookie。
//!
//! fid 是网盘的文件 ID（字符串形式），根目录是 "0"。下载还需要 pick_code（列表里的 pc 字段），
//! 所以 fid 编码成 "{FileId}|{PickCode}|{ParentId}"。
//!
//! 下载直链必须走电脑端加密通道（proapi），网页端接口对大文件直接拒发（50028）；
//! 电脑端和网页端的响应都会下发"下载专用 Cookie"（Set-Cookie），下载请求必须带上。
//! 上传只有 OSS 单次表单直传一条路，没有分片和秒传，上限 5 GB。

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs::File;
use tokio_util::codec::{BytesCodec, FramedRead};

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, UploadCtx,
    UploadProgress, format_unix, public_url, share_session,
};
use crate::drive::pan115_crypto;
use crate::error::{AppError, Result};
use crate::secrets::Credentials;
use serde::Serialize;

const API: &str = "https://webapi.115.com";
/// 回收站的 open 接口走另一个主机
const PROAPI: &str = "https://proapi.115.com";
const APP_API: &str = "https://proapi.115.com";
const UPLOAD_INIT_URL: &str = "https://uplb.115.com/3.0/sampleinitupload.php";
const REFERER: &str = "https://115.com/";
/// 网页版接口的 User-Agent
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                      Chrome/127.0.0.0 Safari/537.36";
/// 电脑端下载接口要求的浏览器 UA（可从版本接口刷新，这里用固定回退值）
const CLIENT_UA: &str = "Mozilla/5.0 115Browser/36.0.1";
/// 115 web 端 files 接口单页上限 1150：小分页会让大目录的列表/重复扫描多花 10 倍 RTT
const PAGE_LIMIT: usize = 1150;
/// OSS 单次表单直传的文件上限
const UPLOAD_MAX_SIZE: u64 = 5 * 1024 * 1024 * 1024;
/// 删除接口的"需要确认"错误码，按文档再发一次即可
const ERRNO_NEED_CONFIRM: i64 = 800_007;
const MOVE_POLL: Duration = Duration::from_millis(400);
const MOVE_POLL_MAX: usize = 20;

pub struct Pan115 {
    http: reqwest::Client,
    cookie: String,
    /// 下载请求要带响应里下发的"下载专用 Cookie"，随取随用
    download_cookie: Mutex<String>,
    /// 分享文件的元数据（转存认领时需要文件名），解析分享时填入
    share_meta: Mutex<std::collections::HashMap<String, String>>,
}

impl Pan115 {
    pub async fn login(http: reqwest::Client, credentials: &Credentials) -> Result<Self> {
        let raw = credentials.get("cookie").map(|s| s.trim()).filter(|s| !s.is_empty());
        let Some(raw) = raw else {
            return Err(AppError::Invalid("请填写 115 网盘的 Cookie".into()));
        };
        let cookie = raw
            .split_once(':')
            .filter(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"))
            .map_or(raw, |(_, value)| value)
            .trim()
            .to_owned();
        if cookie.contains(|c: char| c.is_control()) {
            return Err(AppError::Invalid("Cookie 只能是一行，请只复制 Cookie 的值".into()));
        }
        if !cookie.split(';').any(|pair| pair.trim().starts_with("UID=")) {
            return Err(AppError::Invalid("Cookie 里没有 UID，请确认复制的是已登录 115.com 页面的 Cookie".into()));
        }
        let drive = Self {
            http,
            cookie,
            download_cookie: Mutex::default(),
            share_meta: Mutex::default(),
        };
        // 用容量接口验证 Cookie 是否有效
        let _ = drive.quota().await?;
        Ok(drive)
    }

    /// 返回 (响应 JSON, 响应下发的下载专用 Cookie)
    async fn send(&self, builder: reqwest::RequestBuilder, ua: &str) -> Result<(Value, String)> {
        let response = builder
            .header(reqwest::header::COOKIE, self.cookie.as_str())
            .header(reqwest::header::USER_AGENT, ua)
            .header(reqwest::header::REFERER, REFERER)
            .send()
            .await?;
        let status = response.status();
        let mut cdn_cookie = String::new();
        for value in response.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(pair) = value.to_str() {
                let first = pair.split(';').next().unwrap_or("").trim();
                if !first.is_empty() {
                    if !cdn_cookie.is_empty() {
                        cdn_cookie.push_str("; ");
                    }
                    cdn_cookie.push_str(first);
                }
            }
        }
        let bytes = response.bytes().await?;
        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| {
            if status.is_success() {
                AppError::Api("115 网盘返回了无法识别的内容，可能是登录已失效".into())
            } else {
                AppError::Api(format!("115 网盘请求失败（HTTP {status}）"))
            }
        })?;
        if envelope.get("state").and_then(Value::as_bool) == Some(false)
            || envelope.get("state").and_then(Value::as_i64) == Some(0)
        {
            let errno = envelope.get("errno").or_else(|| envelope.get("error_code")).and_then(Value::as_i64);
            let code = errno.unwrap_or_default();
            if code == 401 || code == 990_001 || code == 990_002 {
                return Err(AppError::Auth("115 网盘登录已失效，请重新复制 Cookie".into()));
            }
            let message = envelope
                .get("error")
                .or_else(|| envelope.get("message"))
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map_or_else(|| "115 网盘接口返回错误".to_owned(), str::to_owned);
            return Err(AppError::Api(format!("{message}（errno {code}）")));
        }
        Ok((envelope, cdn_cookie))
    }

    async fn get_json(&self, url: &str, ua: &str) -> Result<(Value, String)> {
        self.send(self.http.get(url), ua).await
    }

    async fn post_form(&self, url: &str, form: &[(String, String)]) -> Result<(Value, String)> {
        let builder = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded; charset=utf-8")
            .form(form);
        self.send(builder, WEB_UA).await
    }

    fn check(value: &Value) -> Result<()> {
        if value.get("state").and_then(Value::as_bool) == Some(false) {
            let code = value.get("errno").and_then(Value::as_i64).unwrap_or_default();
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map_or_else(|| "115 网盘接口返回错误".to_owned(), str::to_owned);
            return Err(AppError::Api(format!("{message}（errno {code}）")));
        }
        Ok(())
    }

    fn encode_fid(file_id: &str, pick_code: &str, parent: &str) -> String {
        fn pad(s: &str) -> &str {
            if s.is_empty() { "0" } else { s }
        }
        format!("{}|{}|{}", pad(file_id), pad(pick_code), pad(parent))
    }

    fn split_fid(fid: &str) -> Result<(String, String, String)> {        let parts: Vec<&str> = fid.split('|').collect();
        let [id, pc, parent] = parts.as_slice() else {
            return Err(AppError::Invalid(format!("无效的文件标识：{fid}")));
        };
        let clean = |s: &str| -> String {
            if s == "0" && !id.is_empty() { String::new() } else { s.to_owned() }
        };
        Ok((id.to_string(), clean(pc), clean(parent)))
    }

    async fn list_dir(&self, cid: &str, offset: usize) -> Result<Vec<Entry>> {
        let url = format!(
            "{API}/files?aid=1&cid={cid}&o=user_ptime&asc=0&offset={offset}&show_dir=1&limit={PAGE_LIMIT}\
             &snap=0&natsort=1&record_open_time=1&count_folders=1&format=json"
        );
        let (value, _) = self.get_json(&url, WEB_UA).await?;
        Self::check(&value)?;
        Ok(value
            .get("data")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(|item| serde_json::from_value(item.clone()).ok()).collect())
            .unwrap_or_default())
    }

    async fn list_all(&self, cid: &str) -> Result<Vec<Entry>> {
        let mut items = Vec::new();
        for offset in (0..).step_by(PAGE_LIMIT) {
            let page = self.list_dir(cid, offset).await?;
            let count = page.len();
            items.extend(page);
            if count < PAGE_LIMIT {
                break;
            }
        }
        Ok(items)
    }

    /// 个人盘下载直链：先走电脑端加密通道，失败退回网页端接口（小文件仍可用）
    async fn download_link_inner(&self, pick_code: &str) -> Result<(DownloadLink, String)> {
        match self.app_download_link(pick_code).await {
            Ok(link) => Ok(link),
            Err(app_err) => {
                eprintln!("[allpan] 115 电脑端取链失败，退回网页端：{app_err}");
                self.web_download_link(pick_code).await
            }
        }
    }

    /// 电脑端接口：POST proapi/app/chrome/downurl，请求和响应都是加密的
    async fn app_download_link(&self, pick_code: &str) -> Result<(DownloadLink, String)> {
        let key = pan115_crypto::new_key();
        let payload = json!({ "pickcode": pick_code }).to_string();
        let ts = chrono::Utc::now().timestamp();
        let url = format!("{APP_API}/app/chrome/downurl?t={ts}");
        let (value, cdn_cookie) = self
            .send(
                self.http
                    .post(&url)
                    .header(reqwest::header::USER_AGENT, CLIENT_UA)
                    .header(reqwest::header::REFERER, REFERER)
                    .header(reqwest::header::COOKIE, self.cookie.as_str())
                    .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded; charset=utf-8")
                    .form(&[("data", pan115_crypto::encode(&payload, &key))]),
                CLIENT_UA,
            )
            .await?;
        Self::check(&value)?;
        let encrypted = value
            .get("data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("115 电脑端接口没有返回数据".into()))?;
        let decoded: Value = serde_json::from_str(&pan115_crypto::decode(encrypted, &key))
            .map_err(|_| AppError::Api("115 电脑端接口数据无法解密".into()))?;
        // 响应形如 { "<file_id>": { "url": { "url": ... } } }
        let info = decoded
            .as_object()
            .and_then(|map| map.values().next())
            .ok_or_else(|| AppError::Api("115 电脑端接口数据为空".into()))?;
        let file_url = info
            .pointer("/url/url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(file_url)?;
        let size = info.get("file_size").and_then(Value::as_u64);
        Ok((
            DownloadLink { url: file_url.to_owned(), size, headers: vec![("User-Agent", CLIENT_UA.to_owned()), ("Cookie", cdn_cookie.clone())] },
            cdn_cookie,
        ))
    }

    /// 网页端接口：GET files/download?pickcode=，大文件会被拒发
    async fn web_download_link(&self, pick_code: &str) -> Result<(DownloadLink, String)> {
        let url = format!("{API}/files/download?pickcode={pick_code}");
        let (value, cdn_cookie) = self.get_json(&url, CLIENT_UA).await?;
        Self::check(&value)?;
        let file_url = value
            .pointer("/data/file_url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(file_url)?;
        let size = value.pointer("/data/file_size").and_then(Value::as_u64);
        Ok((
            DownloadLink {
                url: file_url.to_owned(),
                size,
                headers: vec![("User-Agent", WEB_UA.to_owned()), ("Cookie", cdn_cookie.clone())],
            },
            cdn_cookie,
        ))
    }
}

#[async_trait]
impl Drive for Pan115 {
    async fn quota(&self) -> Result<Quota> {
        let (value, _) = self
            .get_json(&format!("{API}/files/index_info?count_space_nums=1"), WEB_UA)
            .await?;
        Self::check(&value)?;
        let space = value.pointer("/data/space_info").ok_or_else(|| AppError::Api("没有拿到容量信息".into()))?;
        Ok(Quota {
            total: space.pointer("/all_total/size").and_then(Value::as_u64).unwrap_or(0),
            used: space.pointer("/all_use/size").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let cid = fid.split('|').next().unwrap_or("0");
        Ok(self
            .list_all(cid)
            .await?
            .into_iter()
            .map(|entry| {
                let time = entry.ptime.as_deref().and_then(format_local);
                let is_dir = entry.is_dir();
                // 带 fid 或有大小却被判成文件夹的条目最可疑，记下字段方便对照
                if is_dir && (!entry.fid.is_empty() || entry.size > 0) {
                    eprintln!(
                        "[allpan] 115 列表条目判成了文件夹：name={:?} fid={} cid={} fc={} s={} pc={}",
                        entry.name,
                        entry.fid,
                        entry.cid,
                        entry.file_category,
                        entry.size,
                        if entry.pc.is_empty() { "无" } else { "有" },
                    );
                }
                // 列表里文件夹没有 fid，它自己的 ID 在 cid；拿 fid 会得到 "0"，点进去又回到根目录
                let id = if is_dir && entry.fid.is_empty() { &entry.cid } else { &entry.fid };
                DriveFile {
                    fid: Self::encode_fid(id, &entry.pc, cid),
                    name: entry.name,
                    is_dir,
                    size: (!is_dir).then_some(entry.size),
                    time,
                }
            })
            .collect())
    }

    /// 搜索结果里文件夹没有 fid，cid 是它自己；文件的 cid 是所在目录
    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let keyword = percent_encoding::utf8_percent_encode(keyword, percent_encoding::NON_ALPHANUMERIC);
        let url = format!(
            "{API}/files/search?aid=1&cid=0&offset=0&limit={}&search_value={keyword}&show_dir=1&format=json",
            super::SEARCH_LIMIT
        );
        let (value, _) = self.get_json(&url, WEB_UA).await?;
        Self::check(&value)?;
        let entries: Vec<Entry> = value
            .get("data")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(|item| serde_json::from_value(item.clone()).ok()).collect())
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .map(|entry| {
                let time = entry.ptime.as_deref().and_then(format_local);
                let is_dir = entry.is_dir();
                let fid = if is_dir {
                    Self::encode_fid(&entry.cid, &entry.pc, "0")
                } else {
                    Self::encode_fid(&entry.fid, &entry.pc, &entry.cid)
                };
                DriveFile { fid, name: entry.name, is_dir, size: (!is_dir).then_some(entry.size), time }
            })
            .collect())
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let pid = parent_fid.split('|').next().unwrap_or("0");
        let (value, _) = self
            .post_form(
                &format!("{API}/files/add"),
                &[("pid".to_owned(), pid.to_owned()), ("cname".to_owned(), name.to_owned())],
            )
            .await?;
        Self::check(&value)?;
        let cid = value
            .get("cid")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/data/cid").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到新文件夹的 ID".into()))?;
        Ok(DriveFile {
            fid: Self::encode_fid(cid, "", pid),
            name: name.to_owned(),
            is_dir: true,
            size: None,
            time: Some(super::now_time()),
        })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let (id, _, _) = Self::split_fid(fid)?;
        self.post_form(
            &format!("{API}/files/batch_rename"),
            &[
                ("fid".to_owned(), id.clone()),
                ("file_name".to_owned(), name.to_owned()),
                (format!("files_new_name[{id}]"), name.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// 删除（进回收站）；errno=800007 时按文档再确认一次
    async fn delete(&self, fids: &[String]) -> Result<()> {
        let mut form = vec![("pid".to_owned(), "0".to_owned()), ("ignore_warn".to_owned(), "1".to_owned())];
        for (index, fid) in fids.iter().enumerate() {
            let (id, _, _) = Self::split_fid(fid)?;
            form.push((format!("fid[{index}]"), id));
        }
        let (value, _) = self.post_form(&format!("{API}/rb/delete"), &form).await?;
        let errno = value.get("errno").and_then(Value::as_i64).unwrap_or_default();
        if errno == ERRNO_NEED_CONFIRM {
            let (value, _) = self.post_form(&format!("{API}/rb/delete"), &form).await?;
            Self::check(&value)?;
        }
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let (_, pick_code, _) = Self::split_fid(fid)?;
        if pick_code.is_empty() {
            return Err(AppError::Invalid("文件标识里没有 pick code，请刷新后重试".into()));
        }
        let (link, cookie) = self.download_link_inner(&pick_code).await?;
        *self.download_cookie.lock().expect("cookie lock") = cookie;
        Ok(link)
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        super::ensure_folder_by_list(self, parent_fid, name).await
    }

    /// OSS 单次表单直传：先要上传策略，再把整个文件 POST 到 OSS；没有分片和秒传
    async fn upload(&self, parent_fid: &str, name: &str, src: &std::path::Path, ctx: UploadCtx) -> Result<()> {
        let meta = tokio::fs::metadata(src).await?;
        let size = meta.len();
        if size == 0 {
            return Err(AppError::Invalid("不能上传空文件".into()));
        }
        if size > UPLOAD_MAX_SIZE {
            return Err(AppError::Invalid("115 网页端单文件上传上限 5 GB，更大的文件请用官方客户端".into()));
        }
        (ctx.progress)(UploadProgress::Hashing(0));
        let pid = parent_fid.split('|').next().unwrap_or("0");
        let (init, _) = self
            .post_form(
                UPLOAD_INIT_URL,
                &[
                    ("filename".to_owned(), name.to_owned()),
                    ("filesize".to_owned(), size.to_string()),
                    ("target".to_owned(), format!("U_1_{pid}")),
                    ("path".to_owned(), String::new()),
                ],
            )
            .await?;
        // 成功是裸策略对象；带 state 的是标准错误信封
        if init.get("state").is_some() {
            Self::check(&init)?;
        }
        let host = init
            .get("host")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| AppError::Api("上传会话缺少服务器地址".into()))?;
        let object = init
            .get("object")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Api("上传会话缺少对象键".into()))?;
        let policy = init.get("policy").and_then(Value::as_str).unwrap_or_default();
        let access_id = init.get("accessid").and_then(Value::as_str).unwrap_or_default();
        let signature = init.get("signature").and_then(Value::as_str).unwrap_or_default();
        let callback = init.get("callback").and_then(Value::as_str).unwrap_or_default();
        if policy.is_empty() || access_id.is_empty() || signature.is_empty() || callback.is_empty() {
            return Err(AppError::Api("上传会话不完整".into()));
        }
        let stripped = host.trim_start_matches("https://").trim_start_matches("http://");
        let host_name = stripped.split('/').next().unwrap_or(stripped);
        if !host_name.ends_with(".aliyuncs.com") {
            return Err(AppError::Invalid("上传服务器地址无效".into()));
        }
        let path = host
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split_once('/')
            .map(|(_, p)| format!("/{}", p))
            .unwrap_or_default();

        let file = File::open(src).await?;
        let stream = FramedRead::new(file, BytesCodec::new());
        let body = reqwest::Body::wrap_stream(stream);
        // OSS PostObject 必须带 Signature；file 要放在最后。文件部分给出长度，整个表单才有
        // Content-Length，OSS 不接受分块传输的表单
        let form = reqwest::multipart::Form::new()
            .text("name", name.to_owned())
            .text("key", object.to_owned())
            .text("policy", policy.to_owned())
            .text("OSSAccessKeyId", access_id.to_owned())
            .text("Signature", signature.to_owned())
            .text("success_action_status", "200")
            .text("callback", callback.to_owned())
            .part(
                "file",
                reqwest::multipart::Part::stream_with_length(body, size)
                    .file_name(name.to_owned())
                    .mime_str(mime_type(name))
                    .map_err(|e| AppError::Internal(format!("MIME 解析失败：{e}")))?,
            );
        let url = format!("https://{host_name}{path}");
        let response = tokio::select! {
            response = self.http.post(&url).timeout(Duration::from_secs(7200)).multipart(form).send() => response?,
            () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
        };
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            // OSS 自己的错误是 XML：<Code>…</Code><Message>…</Message>
            let text = String::from_utf8_lossy(&bytes);
            let raw: String = text.chars().take(800).collect();
            eprintln!("[allpan] 115 上传到 OSS 失败（HTTP {status}）：{raw}");
            let tag = |name: &str| {
                let open = format!("<{name}>");
                let start = text.find(&open)? + open.len();
                let len = text[start..].find(&format!("</{name}>"))?;
                Some(text[start..start + len].trim().to_owned()).filter(|s| !s.is_empty())
            };
            match (tag("Code"), tag("Message")) {
                (Some(code), Some(message)) => AppError::Api(format!("上传失败（HTTP {status}，{code}：{message}）")),
                (Some(code), None) => AppError::Api(format!("上传失败（HTTP {status}，{code}）")),
                _ => AppError::Api(format!("上传失败（HTTP {status}）")),
            }
        })?;
        if value.get("state").and_then(Value::as_bool) == Some(false) {
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or("上传失败");
            return Err(AppError::Api(message.to_owned()));
        }
        let file_id = value
            .pointer("/data/file_id")
            .and_then(Value::as_str)
            .or_else(|| value.get("file_id").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        if file_id.is_empty() {
            return Err(AppError::Api("上传完成但没有拿到文件 ID".into()));
        }
        (ctx.checkpoint)(None);
        Ok(())
    }

    /// 创建分享：先 `share/send`（有效期字段接口没有，建完用 `share/updateshare` 改）
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        let ids: Vec<String> = fids
            .iter()
            .map(|fid| Self::split_fid(fid).map(|(id, _, _)| id))
            .collect::<Result<Vec<_>>>()?;
        if ids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        // 有效期档位：永久 101、1 天 102、7 天 104（30 天 115 不支持档位里没有）
        let duration = match options.expire_days {
            None => "101",
            Some(1) => "102",
            Some(7) => "104",
            Some(days) => {
                return Err(AppError::Invalid(format!("115 网盘的有效期只能是 1、7 天或永久（{days} 天不支持）")));
            }
        };
        let user_id = self
            .cookie
            .split(';')
            .map(str::trim)
            .find_map(|pair| pair.strip_prefix("UID="))
            .map(|uid| uid.split('_').next().unwrap_or(uid).to_owned())
            .filter(|uid| !uid.is_empty())
            .ok_or_else(|| AppError::Invalid("Cookie 里没有 UID，无法创建分享".into()))?;
        let id_text = ids.join(",");
        // 首次分享前确认「公开分享」协议（失败忽略，真正创建时服务端会再判）
        let _ = self
            .post_form(&format!("{API}/user/allow_protocol"), &[("action".to_owned(), "pubshare".to_owned())])
            .await;
        // 预检（ignore_warn=0）拿统计与提示，失败不阻塞真正创建
        let _ = self
            .post_form(
                &format!("{API}/share/send"),
                &[
                    ("user_id".to_owned(), user_id.clone()),
                    ("file_ids".to_owned(), id_text.clone()),
                    ("ignore_warn".to_owned(), "0".to_owned()),
                ],
            )
            .await;
        let (value, _) = self
            .post_form(
                &format!("{API}/share/send"),
                &[
                    ("user_id".to_owned(), user_id),
                    ("file_ids".to_owned(), id_text),
                    ("ignore_warn".to_owned(), "1".to_owned()),
                ],
            )
            .await?;
        Self::check(&value)?;
        // 分享信息在 data 内层，顶层只有 state/error/errno；两层都读
        let field = |name: &str| -> String {
            value
                .pointer(&format!("/data/{name}"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| value.get(name).and_then(Value::as_str).filter(|s| !s.is_empty()))
                .unwrap_or_default()
                .to_owned()
        };
        let share_code = field("share_code");
        if share_code.is_empty() {
            return Err(AppError::Api("没有拿到分享 Key".into()));
        }
        // 有效期只能建完再改；改失败不丢掉已建好的分享，只是提示
        let update = self
            .post_form(
                &format!("{API}/share/updateshare"),
                &[
                    ("share_code".to_owned(), share_code.clone()),
                    ("share_duration".to_owned(), duration.to_owned()),
                ],
            )
            .await;
        let mut warning = None;
        if let Err(e) = &update {
            warning = Some(format!("有效期设置失败（{e}），分享按默认档位生效"));
        } else if let Ok((value, _)) = &update
            && value.get("state").and_then(Value::as_bool) != Some(true)
        {
            let reason = value
                .get("error")
                .or_else(|| value.get("msg"))
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or("未知原因");
            warning = Some(format!("有效期设置失败（{reason}），分享按默认档位生效"));
        }
        let url = field("share_url");
        let url = if url.is_empty() { format!("https://115cdn.com/s/{share_code}") } else { url };
        let password = Some(field("receive_code")).filter(|p| !p.is_empty());
        let link = ShareLink {
            url,
            password: password.clone(),
            // 有效期按所选档位回显；改失败时分享按 115 默认档位生效
            expires_at: options.expire_days.and_then(|days| {
                chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() + i64::from(days) * 86_400, 0)
                    .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            }),
            warning,
        };
        Ok(link)
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let pid = target_fid.split('|').next().unwrap_or("0");
        let mut form = vec![("pid".to_owned(), pid.to_owned())];
        for (index, fid) in fids.iter().enumerate() {
            let (id, _, _) = Self::split_fid(fid)?;
            form.push((format!("fid[{index}]"), id));
        }
        let (value, _) = self.post_form(&format!("{API}/files/move"), &form).await?;
        Self::check(&value)?;
        // 移动是异步任务，轮询进度
        let move_id = value
            .get("move_proid")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/data/move_proid").and_then(Value::as_str))
            .filter(|s| !s.is_empty());
        if let Some(move_id) = move_id {
            for _ in 0..MOVE_POLL_MAX {
                tokio::time::sleep(MOVE_POLL).await;
                let Ok((progress, _)) = self
                    .get_json(&format!("{API}/files/move_progress?move_proid={move_id}"), WEB_UA)
                    .await
                else {
                    return Ok(());
                };
                let percent = progress.pointer("/data/percent").and_then(Value::as_f64).unwrap_or(100.0);
                if percent >= 100.0 {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// 115 网页接口没有提供复制
    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("115 网盘复制"))
    }

    /// 回收站列表（open 接口，offset 分页；条目字段各家不一，宽松解析）
    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        let mut items = Vec::new();
        let mut offset = 0usize;
        for page in 1usize.. {
            super::check_page(page)?;
            let url = format!("{PROAPI}/open/rb/list?limit={PAGE_LIMIT}&offset={offset}");
            let (value, _) = self.get_json(&url, WEB_UA).await?;
            Self::check(&value)?;
            let batch = value.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
            let count = batch.len();
            items.extend(batch.iter().filter_map(parse_trash_item));
            if count < PAGE_LIMIT {
                break;
            }
            offset += count;
        }
        Ok(items)
    }

    /// 恢复回收站文件到原位置
    async fn restore(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let (value, _) = self
            .post_form(&format!("{PROAPI}/open/rb/revert"), &[("tid".to_owned(), fids.join(","))])
            .await?;
        Self::check(&value)
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let (value, _) = self
            .post_form(&format!("{PROAPI}/open/rb/del"), &[("tid".to_owned(), fids.join(","))])
            .await?;
        Self::check(&value)
    }

    /// 清空回收站：rb/del 不带 tid 即全部清空
    async fn empty_trash(&self) -> Result<()> {
        let (value, _) = self.post_form(&format!("{PROAPI}/open/rb/del"), &[]).await?;
        Self::check(&value)
    }

    /// 115 的分享解析：列表匿名（需要 receive_code，即提取码），直链要分享者 UID。
    /// 分享会话编码 "{share_code}|{receive_code}|{user_id}"。
    async fn open_share(&self, share_id: &str, password: Option<&str>) -> Result<OpenedShare> {
        let receive_code = password.unwrap_or_default().to_owned();
        let page = self.share_page(share_id, &receive_code, "0", 0).await?;
        let title = page.title.filter(|t| !t.is_empty()).unwrap_or_else(|| share_id.to_owned());
        let session = ShareSession {
            share_code: share_id.to_owned(),
            receive_code,
            user_id: page.user_id.unwrap_or_default(),
        };
        Ok(OpenedShare { title, session: serde_json::to_string(&session)?, root: "0".to_owned() })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        let cid = dir.split('|').next().unwrap_or("0");
        let mut items = Vec::new();
        let mut offset = 0usize;
        for index in 1usize.. {
            super::check_page(index)?;
            let page = self.share_page(&s.share_code, &s.receive_code, cid, offset).await?;
            let count = page.entries.len();
            items.extend(page.entries.into_iter().map(|entry| {
                let is_dir = entry.is_dir();
                // 分享里文件夹用 cid 当 ID；文件用 fid，并带父目录以便构造分享直链
                let fid = if is_dir {
                    Self::encode_fid(&entry.cid, &entry.pc, cid)
                } else {
                    Self::encode_fid(&entry.fid, &entry.pc, &entry.cid)
                };
                DriveFile {
                    fid,
                    name: entry.name,
                    is_dir,
                    size: (!is_dir).then_some(entry.size),
                    time: format_local(&entry.ptime.unwrap_or_default()),
                }
            }));
            offset += count;
            // offset 是索引分页：空页、已取满 total 说明到底了。有 total 时以它为准，
            // 服务端每页给得比 PAGE_LIMIT 少也能接着翻；没有 total 才看本页是否不满
            if count == 0 || (page.total > 0 && items.len() >= page.total) || (page.total == 0 && count < PAGE_LIMIT) {
                break;
            }
        }
        Ok(items)
    }

    /// 转存分享里的文件到自己的网盘（进回收站可删）
    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        let to_cid = target_fid.split('|').next().unwrap_or("0");
        for fid in fids {
            let (id, _, _) = Self::split_fid(fid)?;
            let (value, _) = self
                .post_form(
                    &format!("{API}/share/receive"),
                    &[
                        ("share_code".to_owned(), s.share_code.clone()),
                        ("receive_code".to_owned(), s.receive_code.clone()),
                        ("file_id".to_owned(), id),
                        ("cid".to_owned(), to_cid.to_owned()),
                    ],
                )
                .await?;
            Self::check(&value)?;
        }
        Ok(())
    }

    /// 分享文件直链：先走网页端 share/downurl（带分享者 UID）；
    /// 大文件被拒（50029）时转存到临时文件夹再用电脑端接口取链，下载完清理
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let (id, _pick_code, _parent) = Self::split_fid(fid)?;
        if s.user_id.is_empty() {
            return Err(AppError::Api("没有拿到分享者 ID，请重新解析链接".into()));
        }
        let url = format!(
            "{API}/share/downurl?dl=1&user_id={}&share_code={}&file_id={id}{}",
            enc(&s.user_id),
            enc(&s.share_code),
            if s.receive_code.is_empty() {
                String::new()
            } else {
                format!("&receive_code={}", enc(&s.receive_code))
            },
        );
        let referer = share_referer(&s.share_code, &s.receive_code);
        let web = self.get_json(&url, CLIENT_UA).await;
        if let Ok((value, cdn_cookie)) = web {
            match Self::check(&value) {
                Ok(()) => {
                    let file_url = ["file_url_302", "file_url"]
                        .iter()
                        .find_map(|key| value.pointer(&format!("/data/{key}")).and_then(Value::as_str))
                        .filter(|u| !u.is_empty())
                        .or_else(|| {
                            value.pointer("/data/url/url").and_then(Value::as_str).filter(|u| !u.is_empty())
                        });
                    if let Some(file_url) = file_url {
                        public_url(file_url)?;
                        let size = value.pointer("/data/fs").and_then(Value::as_u64);
                        return Ok(ShareDownload {
                            link: DownloadLink {
                                url: file_url.to_owned(),
                                size,
                                headers: vec![
                                    ("User-Agent", CLIENT_UA.to_owned()),
                                    ("Referer", referer.clone()),
                                    ("Cookie", cdn_cookie),
                                ],
                            },
                            cleanup: None,
                        });
                    }
                }
                Err(e) => eprintln!("[allpan] 115 分享直链被拒，尝试转存取链：{e}"),
            }
        }
        // 大文件 50029：转存到临时文件夹 → 按文件名认领（拿 pick_code）→ 电脑端取链
        let name = self
            .share_meta
            .lock()
            .expect("meta lock")
            .get(fid)
            .cloned()
            .unwrap_or_else(|| format!("file-{id}"));
        let temp_dir = self.ensure_temp_dir().await?;
        let saved = self.receive_share(&s.share_code, &s.receive_code, &id, &temp_dir).await;
        if let Err(e) = saved {
            self.remove_temp_dir(&temp_dir).await;
            return Err(e);
        }
        let new_pick = match self.claim_saved_file(&temp_dir, &name).await {
            Some(entry) => entry.pc,
            None => {
                self.remove_temp_dir(&temp_dir).await;
                return Err(AppError::Api("转存完成但没有找到新文件".into()));
            }
        };
        match self.app_download_link(&new_pick).await {
            Ok((link, cdn_cookie)) => Ok(ShareDownload {
                link: DownloadLink {
                    headers: vec![
                        ("User-Agent", CLIENT_UA.to_owned()),
                        ("Referer", referer),
                        ("Cookie", cdn_cookie),
                    ],
                    ..link
                },
                cleanup: Some(temp_dir),
            }),
            Err(e) => {
                self.remove_temp_dir(&temp_dir).await;
                Err(e)
            }
        }
    }
}

/// 分享相关
impl Pan115 {
    /// 分享列表单页；同时带回分享者 UID、标题和文件元数据
    async fn share_page(
        &self,
        share_code: &str,
        receive_code: &str,
        cid: &str,
        offset: usize,
    ) -> Result<SharePage> {
        let referer = share_referer(share_code, receive_code);
        let url = format!(
            "{API}/share/snap?share_code={}&receive_code={}&offset={offset}&limit={PAGE_LIMIT}\
             &asc=0&cid={}&format=json",
            enc(share_code),
            enc(receive_code),
            enc(cid),
        );
        let (value, _) = self.send(self.http.get(&url).header(reqwest::header::REFERER, referer), WEB_UA).await?;
        Self::check(&value)?;
        let user_id = value
            .pointer("/data/userinfo/user_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = value
            .pointer("/data/shareinfo/share_title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let total = value.pointer("/data/count").and_then(Value::as_u64).unwrap_or(0) as usize;
        let entries: Vec<Entry> = value
            .pointer("/data/list")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(|item| serde_json::from_value(item.clone()).ok()).collect())
            .unwrap_or_default();
        // 把文件名记进元数据表，转存认领时要用
        let mut meta = self.share_meta.lock().expect("meta lock");
        for entry in &entries {
            let key = if entry.is_dir() {
                Self::encode_fid(&entry.cid, &entry.pc, cid)
            } else {
                Self::encode_fid(&entry.fid, &entry.pc, &entry.cid)
            };
            meta.insert(key, entry.name.clone());
        }
        Ok(SharePage { entries, total, user_id: Some(user_id), title: Some(title) })
    }

    /// 网盘根目录下"115临时"里的一个新子文件夹
    async fn ensure_temp_dir(&self) -> Result<String> {
        let root = self.list_all("0").await?;
        let temp_root = match root.iter().find(|e| e.is_dir() && e.name == "115临时") {
            Some(e) => e.fid.clone(),
            None => {
                let created = self.create_folder("0", "115临时").await?;
                created.fid.split('|').next().unwrap_or("0").to_owned()
            }
        };
        let sub = self.create_folder(&temp_root, "allpan-tmp").await?;
        Ok(sub.fid.split('|').next().unwrap_or("0").to_owned())
    }

    async fn remove_temp_dir(&self, cid: &str) {
        if let Err(e) = self.delete(&[cid.to_owned()]).await {
            eprintln!("[allpan] 删除 115 临时文件夹失败：{e}");
        }
    }

    /// 转存一个分享文件到 cid 目录
    async fn receive_share(&self, share_code: &str, receive_code: &str, file_id: &str, cid: &str) -> Result<()> {
        let (value, _) = self
            .post_form(
                &format!("{API}/share/receive"),
                &[
                    ("share_code".to_owned(), share_code.to_owned()),
                    ("receive_code".to_owned(), receive_code.to_owned()),
                    ("file_id".to_owned(), file_id.to_owned()),
                    ("cid".to_owned(), cid.to_owned()),
                ],
            )
            .await?;
        Self::check(&value)?;
        Ok(())
    }

    /// 转存后列表有延迟，按文件名在 cid 目录里认领新文件（拿 pick_code）
    async fn claim_saved_file(&self, cid: &str, name: &str) -> Option<Entry> {
        let base = name.split('.').next().unwrap_or(name).to_owned();
        for attempt in 0..5 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let Ok(entries) = self.list_all(cid).await else { continue };
            if let Some(hit) = entries.into_iter().find(|entry| {
                entry.name == name || (entry.name.starts_with(&format!("{base}(")) && entry.name.ends_with(')'))
            }) {
                return Some(hit);
            }
        }
        None
    }
}

/// 115 分享页的 Referer（分享直链校验它）
fn share_referer(share_code: &str, receive_code: &str) -> String {
    if receive_code.is_empty() {
        format!("https://115cdn.com/s/{share_code}")
    } else {
        format!("https://115cdn.com/s/{share_code}?password={receive_code}&")
    }
}

fn enc(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// 115 的 UpdateAt 是秒级时间戳字符串
fn format_local(value: &str) -> Option<String> {    let secs = value.trim().parse::<i64>().ok()?;
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
}

/// 猜文件 MIME（OSS 表单直传的 file part 要求带）
fn mime_type(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" | "m4v" | "mov" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "txt" | "md" | "log" => "text/plain",
        "exe" | "dll" | "msi" | "iso" | "apk" | "bin" | "dat" | "7z_" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

/// 回收站条目字段名不统一（id/n/s 或 file_id/file_name/file_size），宽松解析；
/// 文件夹带 fid（文件夹的 pick_code），文件只有 pc
fn parse_trash_item(item: &Value) -> Option<DriveFile> {
    let get = |keys: &[&str]| keys.iter().find_map(|k| item.get(*k));
    let raw_id = get(&["id", "tid", "file_id"])?;
    let id = match raw_id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let name = get(&["n", "file_name", "name"])
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let size = get(&["s", "file_size", "size"]).and_then(Value::as_u64);
    let dir = get(&["fid"]).is_some() && get(&["pc", "pick_code"]).is_none();
    let time = get(&["t", "update_time", "pt"])
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .and_then(format_unix);
    Some(DriveFile {
        fid: id,
        name: if name.is_empty() { "未命名".to_owned() } else { name },
        is_dir: dir,
        size: (!dir).then_some(size.unwrap_or(0)),
        time,
    })
}

#[derive(Deserialize)]
struct Entry {
    // 分享快照里这几个字段数字、字符串都出现过，一个类型不对整页就解析失败
    #[serde(default, rename = "fid", deserialize_with = "super::lenient::id")]
    fid: String,
    #[serde(default, rename = "cid", deserialize_with = "super::lenient::id")]
    cid: String,
    #[serde(default, rename = "n")]
    name: String,
    #[serde(default, rename = "s", deserialize_with = "super::lenient::u64")]
    size: u64,
    #[serde(default, rename = "fc", deserialize_with = "super::lenient::i64")]
    file_category: i64,
    #[serde(default, rename = "pc", deserialize_with = "super::lenient::id")]
    pc: String,
    #[serde(default, rename = "t", deserialize_with = "super::lenient::opt_string")]
    ptime: Option<String>,
    /// 只有文件有 sha1，文件夹没有
    #[serde(default, rename = "sha", deserialize_with = "super::lenient::id")]
    sha: String,
}

impl Entry {
    /// 有 sha1 的一定是文件（刚上传的文件 fc 可能还没填对）；否则 fc=0 是文件，1 是文件夹，
    /// 没有 fid 的按文件夹处理
    fn is_dir(&self) -> bool {
        if !self.sha.is_empty() {
            return false;
        }
        if self.fid.is_empty() {
            return true;
        }
        self.file_category == 1
    }
}

#[derive(Deserialize)]
struct SharePage {
    #[serde(default)]
    entries: Vec<Entry>,
    #[serde(default)]
    total: usize,
    user_id: Option<String>,
    title: Option<String>,
}

/// 分享访问凭据，前端原样传回
#[derive(Serialize, Deserialize)]
struct ShareSession {
    share_code: String,
    receive_code: String,
    user_id: String,
}
