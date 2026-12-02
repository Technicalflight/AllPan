//! 夸克网盘（PC 客户端接口），凭据是 pan.quark.cn 的 Cookie。
//!
//! fid 是网盘的文件 ID；分享里的文件是 "{fid}:{share_fid_token}:{pdir_fid}"，
//! 列目录用 pdir_fid，转存和直链还要 fid_token。根目录 fid 是 "0"。
//!
//! 接口响应是 { status: 200, code: 0, data: … }；失败时 code 非 0。
//! 取直链的响应会下发 __puus/__pus Cookie，直链签名和取链时刻的 Cookie 绑定，
//! 所以每次响应都要把这两个 Cookie 合并回会话，下载请求带上合并后的 Cookie。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use md5::{Digest, Md5};
use sha1::Sha1;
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

/// 夸克和 UC 网盘是同一套后端，只有域名、客户端通道和 User-Agent 不同
pub struct Site {
    label: &'static str,
    api: &'static str,
    origin: &'static str,
    /// 接口要求 PC 客户端的 User-Agent
    ua: &'static str,
    /// 所有接口都带的公共参数：PC 客户端通道
    pr_fr: [(&'static str, &'static str); 2],
    /// 下载直链要带的 Referer
    download_referer: Option<&'static str>,
}

pub const QUARK: Site = Site {
    label: "夸克网盘",
    api: "https://drive-pc.quark.cn",
    origin: "https://pan.quark.cn",
    ua: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
         quark-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.12-a038f7b798 Safari/537.36 \
         Channel/pckk_other_ch",
    pr_fr: [("pr", "ucpro"), ("fr", "pc")],
    download_referer: None,
};

pub const UC: Site = Site {
    label: "UC 网盘",
    api: "https://pc-api.uc.cn",
    origin: "https://drive.uc.cn",
    ua: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
         uc-cloud-drive/1.6.1 Chrome/100.0.4896.160 Electron/18.3.5.16-b62cf9c50d Safari/537.36 \
         Channel/ucpan_other_ch",
    pr_fr: [("pr", "UCBrowser"), ("fr", "pc")],
    // UC 的下载直链按 Referer 限速，不带会被压到约 100KB/s
    download_referer: Some("https://drive.uc.cn/"),
};

const PAGE_SIZE: usize = 100;
/// 文件管理类接口（删除、重命名、移动）要求带空的 uc_param_str
const UC_PARAM: [(&str, &str); 1] = [("uc_param_str", "")];
const TASK_POLL: Duration = Duration::from_millis(600);
const TASK_TIMEOUT: Duration = Duration::from_secs(60);
const MB: u64 = 1024 * 1024;
/// OSS 分片大小；服务端会在 pre 响应的 metadata.part_size 里给更精确的值
const PART_SIZE: u64 = 8 * MB;
/// OSS 签名串里的 x-oss-user-agent，必须与请求头逐字一致
const OSS_AGENT: &str = "aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit";
const HASH_BUF: usize = 1 << 20;
const HASH_REPORT: u64 = 16 * MB;
/// 上传分片的请求超时
const PART_TIMEOUT: Duration = Duration::from_secs(600);

pub struct Quark {
    http: reqwest::Client,
    site: &'static Site,
    cookie: Mutex<String>,
}

/// 请求用的 Cookie 快照，下载请求要带同一份
struct Cookie(String);

impl Quark {
    pub fn login(http: reqwest::Client, credentials: &Credentials, site: &'static Site) -> Result<Self> {
        let cookie = cookie_from(credentials, site)?;
        let drive = Self { http, site, cookie: Mutex::new(cookie) };
        Ok(drive)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.site.api)
    }

    fn cookie(&self) -> Cookie {
        Cookie(self.cookie.lock().expect("cookie lock").clone())
    }

    /// Set-Cookie 里的 __puus / __pus 合并回会话 Cookie；直链签名依赖它们
    fn merge_cookies(&self, headers: &reqwest::header::HeaderMap) {
        let mut current = self.cookie.lock().expect("cookie lock");
        for value in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(pair) = value.to_str() else { continue };
            let first = pair.split(';').next().unwrap_or("").trim();
            let Some((name, val)) = first.split_once('=') else { continue };
            if !matches!(name.trim(), "__puus" | "__pus") || val.trim().is_empty() {
                continue;
            }
            let kv = format!("{}={}", name.trim(), val.trim());
            let mut kept: Vec<&str> = current
                .split(';')
                .map(str::trim)
                .filter(|p| !p.is_empty() && !p.starts_with(&format!("{}=", name.trim())))
                .collect();
            kept.push(&kv);
            *current = kept.join("; ");
        }
    }

    fn request(&self, builder: reqwest::RequestBuilder, cookie: &Cookie) -> reqwest::RequestBuilder {
        builder
            .header(reqwest::header::COOKIE, &cookie.0)
            .header(reqwest::header::USER_AGENT, self.site.ua)
            .header(reqwest::header::ORIGIN, self.site.origin)
            .header(reqwest::header::REFERER, self.site.origin)
    }

    /// 发请求并检查响应外层；成功返回 data 部分
    async fn call<T: DeserializeOwned>(&self, builder: reqwest::RequestBuilder) -> Result<T> {
        let cookie = self.cookie();
        let response = self.request(builder, &cookie).send().await?;
        self.merge_cookies(response.headers());
        let status = response.status();
        let bytes = response.bytes().await?;
        let label = self.site.label;
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| {
            if status.is_success() {
                AppError::Api(format!("{label}返回了无法识别的内容，可能是登录已失效"))
            } else {
                AppError::Api(format!("{label}请求失败（HTTP {status}）"))
            }
        })?;
        if envelope.status != Some(200) && envelope.code != Some(0) {
            let code = envelope.code.unwrap_or_default();
            if code == 31001 {
                return Err(AppError::Auth(format!("{label}登录已失效，请重新登录")));
            }
            let message = envelope.message.filter(|m| !m.is_empty()).unwrap_or_else(|| format!("{label}接口返回错误"));
            // Spring 风格的错误页（404 路由等）没有 code 字段：显示真实 HTTP 状态
            // 而不是把缺失的 code 误报成 0
            let code_text = match envelope.code {
                Some(code) => format!("code {code}"),
                None => format!("HTTP {}", envelope.status.map(|s| s.to_string()).unwrap_or_else(|| status.to_string())),
            };
            return Err(AppError::Api(format!("{message}（{code_text}）")));
        }
        let data = envelope.data.unwrap_or(Value::Null);
        Ok(serde_json::from_value(data)?)
    }

    async fn post_json<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T> {
        let builder = self
            .http
            .post(self.url(path))
            // 所有接口都必须带 PC 客户端通道标识，缺了会被当成未登录（401 / code 31001）
            .query(&self.site.pr_fr)
            .json(&body);
        self.call(builder).await
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let builder = self.http.get(self.url(path)).query(&self.site.pr_fr).query(query);
        self.call(builder).await
    }

    /// 带分页的列表；data.list 不足一页时结束
    async fn list_page<T: DeserializeOwned>(&self, path: &str, mut query: Vec<(&str, String)>) -> Result<Vec<T>> {
        let mut items = Vec::new();
        for page in 1u32.. {
            super::check_page(page as usize)?;
            let page_text = page.to_string();
            query.push(("_page", page_text));
            query.push(("_size", PAGE_SIZE.to_string()));
            let query_ref: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let page: ListPage<T> = self.get_json(path, &query_ref).await?;
            let count = page.list.len();
            items.extend(page.list);
            if count < PAGE_SIZE {
                break;
            }
            query.pop();
            query.pop();
        }
        Ok(items)
    }

    /// 轮询异步任务直到完成；task_id 为空表示已经完成（同步接口）
    async fn wait_task(&self, task_id: &str) -> Result<()> {
        let started = Instant::now();
        let mut retry = 0u32;
        loop {
            tokio::time::sleep(TASK_POLL).await;
            let query = [("task_id", task_id), ("retry_index", &retry.to_string())];
            retry += 1;
            let task: TaskData = self.get_json("/1/clouddrive/task", &query).await?;
            if task.finished_at.unwrap_or(0) > 0 || task.status == Some(2) || task.task_status == Some(2) {
                return Ok(());
            }
            if started.elapsed() > TASK_TIMEOUT {
                return Err(AppError::Api("操作仍在后台进行，请稍后刷新查看结果".into()));
            }
        }
    }

    /// POST 后如果回了 task_id 就等任务完成；data 可能是 null 或不带 task_id（同步完成）
    async fn post_task(&self, path: &str, body: Value) -> Result<()> {
        let data: Value = self.post_json(path, body).await?;
        if let Some(id) = data.get("task_id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
            self.wait_task(id).await?;
        }
        Ok(())
    }

    /// 异步任务接口（转存、移动、删除）提交后等它完成；调用方只需要知道提交成功
    async fn run_task(&self, builder: reqwest::RequestBuilder) -> Result<()> {
        let data: TaskRef = self.call(builder).await?;
        if let Some(id) = data.task_id.filter(|id| !id.is_empty()) {
            self.wait_task(&id).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Drive for Quark {
    async fn quota(&self) -> Result<Quota> {
        let member: Member = self
            .get_json("/1/clouddrive/member", &[("fetch_subscribe", "true"), ("_ch", "home")])
            .await?;
        Ok(Quota { used: member.use_capacity, total: member.total_capacity })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let files = self
            .list_page(
                "/1/clouddrive/file/sort",
                vec![("pdir_fid", fid.to_owned()), ("_sort", "file_type:asc,file_name:asc".to_owned()), ("_fetch_total", "1".to_owned())],
            )
            .await?;
        Ok(files.into_iter().map(Entry::into_file).collect())
    }

    /// 夸克和 UC 网页端共用的搜索接口，只取第一页
    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let size = super::SEARCH_LIMIT.to_string();
        let query = [
            ("q", keyword),
            ("_page", "1"),
            ("_size", size.as_str()),
            ("_fetch_total", "1"),
            ("_sort", "file_type:desc,updated_at:desc"),
            ("_is_hl", "0"),
        ];
        let page: ListPage<Entry> = self.get_json("/1/clouddrive/file/search", &query).await?;
        Ok(page.list.into_iter().map(Entry::into_file).collect())
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let created: Created = self
            .post_json("/1/clouddrive/file", json!({ "pdir_fid": parent_fid, "file_name": name, "dir_path": "", "dir_init_lock": false }))
            .await?;
        Ok(DriveFile { fid: created.fid, name: name.to_owned(), is_dir: true, size: None, time: Some(super::now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let builder = self
            .http
            .post(self.url("/1/clouddrive/file/rename"))
            .query(&self.site.pr_fr)
            .query(&UC_PARAM)
            .json(&json!({ "fid": fid, "file_name": name }));
        self.call::<Value>(builder).await?;
        Ok(())
    }

    async fn delete(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let builder = self
            .http
            .post(self.url("/1/clouddrive/file/delete"))
            .query(&self.site.pr_fr)
            .query(&UC_PARAM)
            .json(&json!({
                "action_type": 2,
                "filelist": fids,
                "exclude_fids": [],
            }));
        self.run_task(builder).await?;
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let links: Vec<DownloadItem> = self
            .post_json("/1/clouddrive/file/download?sys=win32&ve=3.23.2", json!({ "fids": [fid] }))
            .await?;
        into_link(links.into_iter().next(), &self.cookie().0, self.site)
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        super::ensure_folder_by_list(self, parent_fid, name).await
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let builder = self
            .http
            .post(self.url("/1/clouddrive/file/move"))
            .query(&self.site.pr_fr)
            .query(&UC_PARAM)
            .json(&json!({
            "action_type": 1,
            "to_pdir_fid": target_fid,
            "filelist": fids,
            "exclude_fids": [],
        }));
        self.run_task(builder).await?;
        Ok(())
    }

    /// 夸克 / UC 网页接口没有提供复制
    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("该网盘的复制"))
    }

    /// 回收站：网页端用的是 recycle/*（条目 ID 是 record_id）；旧的 trash/* 在 UC 上会回
    /// 14001（api not correct）。先走 recycle，接口不存在才退回 trash
    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        let items = match self
            .list_page::<TrashEntry>("/1/clouddrive/file/recycle/list", vec![("_fetch_total", "1".to_owned())])
            .await
        {
            Err(e) if api_missing(&e) => {
                self.list_page::<TrashEntry>(
                    "/1/clouddrive/file/trash/list",
                    vec![("_fetch_total", "1".to_owned()), ("_sort", "delete_at:desc".to_owned())],
                )
                .await?
            }
            other => other?,
        };
        Ok(items.into_iter().map(TrashEntry::into_file).collect())
    }

    /// 恢复回收站文件到原位置
    async fn restore(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        match self.post_task("/1/clouddrive/file/recycle/restore", json!({ "select_mode": 2, "record_list": fids })).await {
            Err(e) if api_missing(&e) => {
                self.post_task("/1/clouddrive/file/trash/recover", json!({ "trash_fids": fids, "action": "recover" }))
                    .await
            }
            other => other,
        }
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        match self.post_task("/1/clouddrive/file/recycle/remove", json!({ "select_mode": 2, "record_list": fids })).await {
            Err(e) if api_missing(&e) => {
                self.post_task("/1/clouddrive/file/trash/delete", json!({ "trash_fids": fids })).await
            }
            other => other,
        }
    }

    /// recycle 没有单独的清空接口，列出全部后彻底删除
    async fn empty_trash(&self) -> Result<()> {
        let listed = self
            .list_page::<TrashEntry>("/1/clouddrive/file/recycle/list", vec![("_fetch_total", "1".to_owned())])
            .await;
        match listed {
            Err(e) if api_missing(&e) => self.post_task("/1/clouddrive/file/trash/clean", json!({})).await,
            Err(e) => Err(e),
            Ok(items) => {
                let ids: Vec<String> = items.into_iter().map(|item| item.into_file().fid).collect();
                for chunk in ids.chunks(PAGE_SIZE) {
                    self.post_task("/1/clouddrive/file/recycle/remove", json!({ "select_mode": 2, "record_list": chunk }))
                        .await?;
                }
                Ok(())
            }
        }
    }

    async fn open_share(&self, share_id: &str, password: Option<&str>) -> Result<OpenedShare> {
        let token: ShareTokenData = self
            .post_json(
                "/1/clouddrive/share/sharepage/token",
                json!({ "pwd_id": share_id, "passcode": password.unwrap_or_default() }),
            )
            .await?;
        let title = Some(token.title).filter(|t| !t.is_empty()).unwrap_or_else(|| share_id.to_owned());
        let session = ShareSession { pwd_id: share_id.to_owned(), stoken: token.stoken };
        Ok(OpenedShare { title, session: serde_json::to_string(&session)?, root: "0".to_owned() })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        let pdir = dir.split(':').next().unwrap_or(dir);
        let stoken = s.stoken.clone();
        let pwd_id = s.pwd_id.clone();
        let files = self
            .list_page::<Entry>(
                "/1/clouddrive/share/sharepage/detail",
                vec![
                    ("pwd_id", pwd_id),
                    ("stoken", stoken),
                    ("pdir_fid", pdir.to_owned()),
                    ("ver", "2".to_owned()),
                    ("force", "0".to_owned()),
                    ("_fetch_banner", "0".to_owned()),
                    ("_fetch_share", "0".to_owned()),
                    ("_fetch_total", "1".to_owned()),
                    ("_sort", "file_type:asc,file_name:asc".to_owned()),
                ],
            )
            .await?;
        Ok(files.into_iter().map(|e| e.into_share_file(&s)).collect())
    }

    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        // 分享里的 fid 是 "{fid}:{token}:{pdir_fid}"
        let mut fid_list = Vec::with_capacity(fids.len());
        let mut token_list = Vec::with_capacity(fids.len());
        let mut pdir = None;
        for fid in fids {
            let parts: Vec<&str> = fid.splitn(3, ':').collect();
            let [id, token, parent] = parts.as_slice() else {
                return Err(AppError::Invalid(format!("无效的文件标识：{fid}")));
            };
            fid_list.push((*id).to_owned());
            token_list.push((*token).to_owned());
            pdir = Some((*parent).to_owned());
        }
        let builder = self.http.post(self.url("/1/clouddrive/share/sharepage/save")).json(&json!({
            "pwd_id": s.pwd_id,
            "stoken": s.stoken,
            "pdir_fid": pdir.unwrap_or_else(|| "0".to_owned()),
            "to_pdir_fid": target_fid,
            "fid_list": fid_list,
            "fid_token_list": token_list,
            "scene": "link",
        }));
        self.run_task(builder).await?;
        Ok(())
    }

    /// 我创建的分享（夸克/UC 同一套接口）。已按网页版抓包校准（2026-11-29）：
    /// GET /1/clouddrive/share/mypage/detail，_page/_size 翻页，
    /// _order_field=created_at&_order_type=desc&_filter=all&_share_type=0,1
    async fn list_my_shares(&self) -> Result<Vec<ShareRecord>> {
        let mut records = Vec::new();
        loop {
            let page = (records.len() / 50 + 1).to_string();
            let page_data: Value = self
                .get_json(
                    "/1/clouddrive/share/mypage/detail",
                    &[
                        ("_page", page.as_str()),
                        ("_size", "50"),
                        ("_order_field", "created_at"),
                        ("_order_type", "desc"),
                        ("_fetch_total", "1"),
                        ("_filter", "all"),
                        ("_share_type", "0,1"),
                    ],
                )
                .await?;
            let empty = Vec::new();
            let list = ["list", "share_list", "records"]
                .iter()
                .find_map(|k| page_data.get(*k).and_then(Value::as_array))
                .unwrap_or(&empty);
            records.extend(list.iter().filter_map(parse_quark_share));
            if list.len() < 50 {
                break;
            }
        }
        Ok(records)
    }

    /// 取消分享。已按网页版抓包校准：POST /1/clouddrive/share/delete
    /// {share_ids:[…]}（批量，share_ids 是字符串数组）
    async fn cancel_shares(&self, share_ids: &[String]) -> Result<()> {
        if share_ids.is_empty() {
            return Ok(());
        }
        let builder = self
            .http
            .post(self.url("/1/clouddrive/share/delete"))
            .query(&self.site.pr_fr)
            .query(&UC_PARAM)
            .json(&json!({ "share_ids": share_ids }));
        let _: Value = self.call(builder).await?;
        Ok(())
    }

    /// 分享文件可以直接取下载地址，不用先保存到自己的网盘
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let invalid = || AppError::Invalid(format!("无效的文件标识：{fid}"));
        let parts: Vec<&str> = fid.splitn(3, ':').collect();
        let [id, token, _] = parts.as_slice() else { return Err(invalid()) };
        let links: Vec<DownloadItem> = self
            .post_json(
                "/1/clouddrive/file/download",
                json!({
                    "fids": [id],
                    "fids_token": [token],
                    "pwd_id": s.pwd_id,
                    "stoken": s.stoken,
                    "speedup_session": "",
                    "token": "",
                }),
            )
            .await?;
        let link = into_link(links.into_iter().next(), &self.cookie().0, self.site)?;
        Ok(ShareDownload { link, cleanup: None })
    }

    /// 创建分享是异步任务：提交后轮询拿到 share_id，再查分享信息拿链接
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        if fids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        // 固定的有效期档位
        let expired_type = match options.expire_days {
            None => 1,
            Some(1) => 2,
            Some(7) => 3,
            Some(30) => 4,
            Some(days) => {
                let label = self.site.label;
                return Err(AppError::Invalid(format!("{label}的有效期只能是 1、7、30 天或永久（{days} 天不支持）")));
            }
        };
        let password = options.password.as_deref().unwrap_or_default().to_owned();
        if !password.is_empty() && password.len() != 4 {
            return Err(AppError::Invalid("提取码须为 4 位字符".into()));
        }
        let mut body = json!({
            "fid_list": fids,
            "title": "分享文件",
            "url_type": if password.is_empty() { 1 } else { 2 },
            "expired_type": expired_type,
            "support_error_code": ["41060"],
        });
        if !password.is_empty() {
            body["passcode"] = json!(password);
        }
        let submitted: TaskRef = self.post_json("/1/clouddrive/share", body).await?;
        let task_id = submitted
            .task_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到分享任务".into()))?;
        // 分享任务的完成标志是 share_id 出现，不能只看 status
        let share_id = self.wait_for_share(&task_id).await?;
        let info: ShareInfo = self
            .post_json("/1/clouddrive/share/password", json!({ "share_id": share_id }))
            .await?;
        let url = Some(info.share_url).filter(|u| !u.is_empty()).ok_or_else(|| AppError::Api("没有拿到分享链接".into()))?;
        let expires_at = options.expire_days.and_then(|days| format_unix(now_secs() + i64::from(days) * 86_400));
        Ok(ShareLink { url, password: (!password.is_empty()).then_some(password), expires_at, warning: None })
    }
    /// 夸克上传：pre 建任务 → hash 秒传 → 每片找 auth 换签名 → PUT 到 OSS → XML 合并 → finish
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let meta = fs::metadata(src).await?;
        let size = meta.len();
        if size == 0 {
            return Err(AppError::Invalid("不能上传空文件".into()));
        }
        let now = now_millis();
        let pre: UploadPre = self
            .post_json(
                "/1/clouddrive/file/upload/pre",
                json!({
                    "ccp_hash_update": true,
                    "dir_name": "",
                    "file_name": name,
                    "format_type": mime_type(name),
                    "pdir_fid": parent_fid,
                    "size": size,
                    "l_created_at": now,
                    "l_updated_at": now,
                    "same_path_reuse": false,
                }),
            )
            .await?;
        let task_id = pre
            .task_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到上传任务".into()))?;

        let hashes = hash_file(src, size, &ctx).await?;
        let hash_result: UploadHash = self
            .post_json("/1/clouddrive/file/update/hash", json!({ "md5": hashes.md5, "sha1": hashes.sha1, "task_id": task_id }))
            .await?;
        if hash_result.finish() {
            // 秒传成功
            (ctx.checkpoint)(None);
            return Ok(());
        }

        let bucket = pre
            .bucket
            .filter(|b| !b.is_empty())
            .ok_or_else(|| AppError::Api("上传会话缺少 bucket".into()))?;
        let object_key = pre
            .obj_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| AppError::Api("上传会话缺少 obj_key".into()))?;
        let upload_id = pre
            .upload_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("上传会话缺少 upload_id".into()))?;
        let host = pre
            .upload_url
            .as_deref()
            .and_then(|u| reqwest::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_owned))
            .filter(|h| !h.is_empty())
            .ok_or_else(|| AppError::Api("上传会话缺少上传地址".into()))?;
        let bucket_host = host.starts_with(&format!("{bucket}.")).then(|| host.clone()).unwrap_or(format!("{bucket}.{host}"));
        // 对象键按 / 分段编码：OSS 要求每段单独转义，斜杠本身保留
        let object_path = object_key.split('/').map(enc_oss).collect::<Vec<_>>().join("/");
        let address = format!("https://{bucket_host}/{object_path}");
        let part_size = pre.metadata.as_ref().and_then(|m| m.part_size()).filter(|&s| s > 0).unwrap_or(PART_SIZE);
        let count = size.div_ceil(part_size);

        // 每片：同一时刻取的 date 既要进签名串也要进请求头
        let mut etags: Vec<String> = Vec::new();
        let mut file = fs::File::open(src).await?;
        for index in 0..count {
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let start = index * part_size;
            let len = size.saturating_sub(start).min(part_size);
            let mut buf = vec![0u8; len as usize];
            file.seek(std::io::SeekFrom::Start(start)).await?;
            file.read_exact(&mut buf).await?;

            let date = http_date();
            let auth_meta = format!(
                "PUT\n\n{}\n{date}\nx-oss-date:{date}\nx-oss-user-agent:{OSS_AGENT}\n/{bucket}/{object_key}?partNumber={}&uploadId={upload_id}",
                mime_type(name),
                index + 1,
            );
            let auth: UploadAuth = self
                .post_json(
                    "/1/clouddrive/file/upload/auth",
                    json!({ "auth_info": pre.auth_info, "auth_meta": auth_meta, "task_id": task_id }),
                )
                .await?;
            let authorization = auth.key().ok_or_else(|| AppError::Api("没有拿到分片签名".into()))?;
            let url = format!("{address}?partNumber={}&uploadId={upload_id}", index + 1);
            // Content-Type 必须与签名串里的逐字一致，缺了或多了 charset OSS 都会报 SignatureDoesNotMatch
            let request = self
                .http
                .put(&url)
                .timeout(PART_TIMEOUT)
                .header("Authorization", authorization)
                .header(reqwest::header::CONTENT_TYPE, mime_type(name))
                .header(reqwest::header::REFERER, format!("{}/", self.site.origin))
                .header(reqwest::header::USER_AGENT, self.site.ua)
                .header("x-oss-date", &date)
                .header("x-oss-user-agent", OSS_AGENT)
                .body(buf);
            let response = tokio::select! {
                response = request.send() => response?,
                () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
            };
            let status = response.status();
            if !status.is_success() {
                return Err(AppError::Api(format!("上传分片 {} 失败（HTTP {status}）", index + 1)));
            }
            let etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| AppError::Api(format!("分片 {} 没有返回校验值", index + 1)))?;
            etags.push(etag);
            (ctx.progress)(UploadProgress::Uploading((start + len).min(size)));
        }

        // 合并分片：OSS 通过 callback 通知网盘落库
        (ctx.progress)(UploadProgress::Uploading(size));
        let xml = complete_xml(&etags);
        let date = http_date();
        let content_md5 = STANDARD.encode(Md5::digest(xml.as_bytes()));
        // pre 响应里的 callback 可能已是 base64，也可能不是；统一按原文再 base64 一次，
        // 解码失败说明原本就是 base64，直接沿用
        let raw_callback = pre.callback.as_ref().map(value_to_string).filter(|c| !c.is_empty()).ok_or_else(|| AppError::Api("上传会话缺少 callback".into()))?;
        let callback = match STANDARD.decode(&raw_callback) {
            Ok(_) => raw_callback,
            Err(_) => STANDARD.encode(raw_callback.as_bytes()),
        };
        let auth_meta = format!(
            "POST\n{content_md5}\napplication/xml\n{date}\nx-oss-callback:{callback}\nx-oss-date:{date}\nx-oss-user-agent:{OSS_AGENT}\n/{bucket}/{object_key}?uploadId={upload_id}"
        );
        let auth: UploadAuth = self
            .post_json(
                "/1/clouddrive/file/upload/auth",
                json!({ "auth_info": pre.auth_info, "auth_meta": auth_meta, "task_id": task_id }),
            )
            .await?;
        let authorization = auth.key().ok_or_else(|| AppError::Api("没有拿到合并签名".into()))?;
        let request = self
            .http
            .post(&address)
            .query(&[("uploadId", upload_id.as_str())])
            .timeout(PART_TIMEOUT)
            .header("Authorization", authorization)
            .header("Content-MD5", content_md5)
            .header(reqwest::header::CONTENT_TYPE, "application/xml")
            .header(reqwest::header::REFERER, format!("{}/", self.site.origin))
            .header(reqwest::header::USER_AGENT, self.site.ua)
            .header("x-oss-callback", &callback)
            .header("x-oss-date", &date)
            .header("x-oss-user-agent", OSS_AGENT)
            .body(xml);
        let response = tokio::select! {
            response = request.send() => response?,
            () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
        };
        if !response.status().is_success() {
            return Err(AppError::Api(format!("合并分片失败（HTTP {}）", response.status())));
        }

        self.post_json::<Value>("/1/clouddrive/file/upload/finish", json!({ "obj_key": object_key, "task_id": task_id }))
            .await?;
        (ctx.checkpoint)(None);
        Ok(())
    }
}

impl Quark {
    /// 分享创建任务的轮询：完成且带 share_id 才算成功（普通 impl，避免被 async_trait 重写）
    async fn wait_for_share(&self, task_id: &str) -> Result<String> {
        let started = Instant::now();
        let mut retry = 0u32;
        loop {
            tokio::time::sleep(TASK_POLL).await;
            let query = [("task_id", task_id), ("retry_index", &retry.to_string())];
            retry += 1;
            let task: ShareTaskData = self.get_json("/1/clouddrive/task", &query).await?;
            if let Some(id) = task.share_id.filter(|id| !id.is_empty()) {
                return Ok(id);
            }
            let finished = task.finished_at.unwrap_or(0) > 0 || task.status == Some(2) || task.task_status == Some(2);
            if finished {
                return Err(AppError::Api("分享创建失败".into()));
            }
            if started.elapsed() > TASK_TIMEOUT {
                return Err(AppError::Api("分享创建仍在后台进行，请稍后在网盘里查看".into()));
            }
        }
    }
}

/// 直链响应取第一项；直链签名和取链时刻的 Cookie（__puus）绑定，请求必须带同一份
fn into_link(item: Option<DownloadItem>, cookie: &str, site: &Site) -> Result<DownloadLink> {
    let item = item.ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
    let url = item.download_url.filter(|u| !u.is_empty()).ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
    public_url(&url)?;
    let mut headers = vec![("User-Agent", site.ua.to_owned()), ("Cookie", cookie.to_owned())];
    if let Some(referer) = site.download_referer {
        headers.push(("Referer", referer.to_owned()));
    }
    Ok(DownloadLink { url, size: item.size, headers })
}

/// 接口里个别字段（callback 等）有时是字符串有时是 JSON 对象，统一转成字符串
fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
/// OSS 签名用的 GMT 日期，格式 "EEE, dd MMM yyyy HH:mm:ss GMT"
fn http_date() -> String {
    chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// OSS 要求对象键按 / 分段转义，空格用 %20
fn enc_oss(segment: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'/');
    percent_encoding::utf8_percent_encode(segment, SET).to_string()
}

/// 常见扩展名对应的 MIME；OSS 签名串里的 Content-Type 要和请求头一致
fn mime_type(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" | "mov" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "gz" => "application/gzip",
        "json" => "application/json",
        "txt" | "md" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "ts" => "text/javascript",
        "exe" | "dll" | "msi" | "bat" | "iso" | "apk" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

struct FileHashes {
    md5: String,
    sha1: String,
}

/// 读一遍文件，同时算 MD5 和 SHA-1
async fn hash_file(path: &Path, size: u64, ctx: &UploadCtx) -> Result<FileHashes> {
    let mut file = fs::File::open(path).await?;
    let (mut md5, mut sha1) = (Md5::new(), Sha1::new());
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
        md5.update(&buf[..n]);
        sha1.update(&buf[..n]);
        read_total += n as u64;
        if read_total - reported >= HASH_REPORT {
            (ctx.progress)(UploadProgress::Hashing(read_total));
            reported = read_total;
        }
    }
    if read_total != size {
        return Err(AppError::Invalid("文件在上传期间被修改，请重试".into()));
    }
    Ok(FileHashes { md5: hex::encode(md5.finalize()), sha1: hex::encode(sha1.finalize()) })
}

/// OSS 合并分片的 XML；ETag 里的 & 要转义
fn complete_xml(etags: &[String]) -> String {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (i, etag) in etags.iter().enumerate() {
        xml.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
            i + 1,
            etag.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

fn cookie_from(credentials: &Credentials, site: &Site) -> Result<String> {
    let raw = credentials.get("cookie").map(|s| s.trim()).filter(|s| !s.is_empty());
    let Some(raw) = raw else {
        return Err(AppError::Invalid(format!("请填写{}的 Cookie", site.label)));
    };
    // 允许连同 "Cookie:" 标头名一起粘贴
    let cookie = raw
        .split_once(':')
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"))
        .map_or(raw, |(_, value)| value)
        .trim();
    if cookie.contains(|c: char| c.is_control()) {
        return Err(AppError::Invalid("Cookie 只能是一行，请只复制 Cookie 的值".into()));
    }
    if !cookie.split(';').any(|pair| pair.trim().starts_with("__puus=")) {
        let host = site.origin.trim_start_matches("https://");
        return Err(AppError::Invalid(format!("Cookie 里没有 __puus，请确认复制的是已登录 {host} 页面的 Cookie")));
    }
    Ok(cookie.to_owned())
}

#[derive(Deserialize)]
struct Envelope {
    status: Option<i64>,
    code: Option<i64>,
    message: Option<String>,
    data: Option<Value>,
}

#[derive(Deserialize)]
struct ListPage<T> {
    #[serde(default = "empty_list")]
    list: Vec<T>,
}

fn empty_list<T>() -> Vec<T> {
    Vec::new()
}

/// 分享记录条目的防御式解析：字段名各处不统一，逐字段回退，
/// 解析不出的条目跳过而不是让整列表失败
fn parse_quark_share(entry: &Value) -> Option<ShareRecord> {
    let share_id = ["share_id", "fid", "id"]
        .iter()
        .find_map(|k| match entry.get(*k) {
            Some(Value::Number(n)) => n.as_i64().map(|i| i.to_string()),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        })?;
    let title = ["title", "share_title", "file_name", "share_name"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .unwrap_or_default();
    let created = ["create_at", "created_at", "gmt_create"]
        .iter()
        .find_map(|k| match entry.get(*k) {
            Some(Value::Number(n)) => n.as_i64().and_then(format_unix),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        });
    let password = ["passcode", "pwd", "password"]
        .iter()
        .find_map(|k| entry.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(ShareRecord { share_id, title: title.to_owned(), url: String::new(), created, expire_days: None, password })
}

impl<T> Default for ListPage<T> {
    fn default() -> Self {
        Self { list: Vec::new() }
    }
}

/// 回收站条目：fid 是 `_id`（恢复/彻底删除都用它）
#[derive(Deserialize)]
/// recycle/list 的条目用 record_id，旧的 trash/list 用 _id；两种都可能同时带 fid，
/// 所以分开收，不用 serde 别名（同时出现会报重复字段）
struct TrashEntry {
    #[serde(default)]
    record_id: String,
    #[serde(default, rename = "_id")]
    id: String,
    #[serde(default)]
    fid: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    size: u64,
    #[serde(default, deserialize_with = "deserialize_bool")]
    dir: bool,
    #[serde(default)]
    delete_at: Option<i64>,
    #[serde(default)]
    deleted_at: Option<i64>,
    #[serde(default)]
    updated_at: Option<i64>,
}

impl TrashEntry {
    fn into_file(self) -> DriveFile {
        let fid = [self.record_id, self.id, self.fid].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
        let name = if self.file_name.is_empty() { fid.clone() } else { self.file_name };
        DriveFile {
            fid,
            name,
            is_dir: self.dir,
            size: (!self.dir).then_some(self.size),
            time: self.deleted_at.or(self.delete_at).or(self.updated_at).and_then(format_unix),
        }
    }
}

/// 接口路径不存在时服务端回 code 14001（Bad Parameter: [api not correct]）
fn api_missing(e: &AppError) -> bool {
    matches!(e, AppError::Api(message) if message.ends_with("（code 14001）"))
}

#[derive(Deserialize)]
struct Entry {
    fid: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    size: u64,
    #[serde(default, deserialize_with = "deserialize_bool")]
    dir: bool,
    updated_at: Option<i64>,
    share_fid_token: Option<String>,
    pdir_fid: Option<String>,
}

impl Entry {
    fn into_file(self) -> DriveFile {
        let name = if self.file_name.is_empty() { self.fid.clone() } else { self.file_name };
        DriveFile {
            fid: self.fid,
            name,
            is_dir: self.dir,
            size: (!self.dir).then_some(self.size),
            time: self.updated_at.and_then(format_unix),
        }
    }

    /// 分享里的文件：fid 编码成 "{fid}:{token}:{pdir_fid}"，转存和直链要用 token
    fn into_share_file(self, s: &ShareSession) -> DriveFile {
        let _ = s;
        let token = self.share_fid_token.unwrap_or_default();
        let pdir = self.pdir_fid.unwrap_or_else(|| "0".to_owned());
        let name = if self.file_name.is_empty() { self.fid.clone() } else { self.file_name };
        DriveFile {
            fid: format!("{}:{}:{}", self.fid, token, pdir),
            name,
            is_dir: self.dir,
            size: (!self.dir).then_some(self.size),
            time: self.updated_at.and_then(format_unix),
        }
    }
}

/// 布尔字段有时是 true/false 有时是 0/1
fn deserialize_bool<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Bool(b) => b,
        Value::Number(n) => n.as_i64().unwrap_or_default() != 0,
        Value::String(s) => matches!(s.as_str(), "1" | "true" | "True"),
        _ => false,
    })
}

#[derive(Deserialize)]
struct Member {
    #[serde(default)]
    use_capacity: u64,
    #[serde(default)]
    total_capacity: u64,
}

#[derive(Deserialize)]
struct Created {
    fid: String,
}

#[derive(Deserialize)]
struct TaskRef {
    task_id: Option<String>,
}

#[derive(Deserialize)]
struct ShareTaskData {
    finished_at: Option<i64>,
    status: Option<i64>,
    task_status: Option<i64>,
    share_id: Option<String>,
}

#[derive(Deserialize)]
struct ShareInfo {
    #[serde(default)]
    share_url: String,
}

#[derive(Deserialize)]
struct UploadPre {
    #[serde(default)]
    task_id: Option<String>,
    bucket: Option<String>,
    obj_key: Option<String>,
    upload_id: Option<String>,
    upload_url: Option<String>,
    auth_info: Option<Value>,
    callback: Option<Value>,
    /// 服务端给的 part_size；偶尔以 JSON 字符串的形式返回，所以用 Value 接
    metadata: Option<MetadataField>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MetadataField {
    Map { part_size: Option<u64> },
    /// metadata 有时是 JSON 字符串
    Text(String),
}

impl MetadataField {
    fn part_size(&self) -> Option<u64> {
        match self {
            Self::Map { part_size } => *part_size,
            Self::Text(s) => serde_json::from_str::<MetadataField>(s).ok()?.part_size(),
        }
    }
}

/// 上传链路的响应字段有时类型不稳定（对象/字符串互换），统一先用 Value 接再取值
#[derive(Deserialize)]
struct UploadAuth {
    auth_key: Option<Value>,
}

impl UploadAuth {
    fn key(&self) -> Option<String> {
        self.auth_key.as_ref().map(value_to_string).filter(|k| !k.is_empty())
    }
}

#[derive(Deserialize)]
struct UploadHash {
    #[serde(default)]
    finish: Value,
}

impl UploadHash {
    fn finish(&self) -> bool {
        match &self.finish {
            Value::Bool(b) => *b,
            Value::String(s) => matches!(s.as_str(), "1" | "true" | "True"),
            Value::Number(n) => n.as_i64().unwrap_or_default() != 0,
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct TaskData {
    finished_at: Option<i64>,
    status: Option<i64>,
    task_status: Option<i64>,
}

#[derive(Deserialize)]
struct ShareTokenData {
    stoken: String,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
struct DownloadItem {
    download_url: Option<String>,
    size: Option<u64>,
}

/// 分享访问凭据，前端原样传回
#[derive(Serialize, Deserialize)]
struct ShareSession {
    pwd_id: String,
    stoken: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oss_encoding_and_xml() {
        assert_eq!(enc_oss("a b/c+d"), "a%20b/c%2Bd");
        assert_eq!(enc_oss("保持~/x"), "%E4%BF%9D%E6%8C%81~/x");
        assert_eq!(complete_xml(&[]), "<CompleteMultipartUpload></CompleteMultipartUpload>");
        assert_eq!(
            complete_xml(&["abc".into(), "a&b<c".into()]),
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>abc</ETag></Part>\
             <Part><PartNumber>2</PartNumber><ETag>a&amp;b&lt;c</ETag></Part></CompleteMultipartUpload>"
        );
        let date = http_date();
        assert!(date.ends_with(" GMT") && date.len() == 29, "{date}");
    }

    #[test]
    fn mime_guess() {
        assert_eq!(mime_type("a.MP4"), "video/mp4");
        assert_eq!(mime_type("no.ext"), "application/octet-stream");
        assert_eq!(mime_type("x.unknown"), "application/octet-stream");
    }

    #[test]
    fn cookie_requirements() {
        let cookie = |v: &str| cookie_from(&Credentials::from([("cookie".to_owned(), v.to_owned())]), &QUARK);
        assert!(cookie(" Cookie: __puus=abc; foo=bar ").is_ok());
        assert!(cookie("__pus=x; __puus=y").is_ok());
        assert!(cookie("foo=bar").is_err());
        assert!(cookie("").is_err());
        assert!(cookie("__puus=a;\n__pus=b").is_err());
    }

    #[test]
    fn bool_deserialization() {
        let entry: Entry = serde_json::from_value(json!({ "fid": "f1", "dir": true })).unwrap();
        assert!(entry.dir);
        let entry: Entry = serde_json::from_value(json!({ "fid": "f2", "dir": "1" })).unwrap();
        assert!(entry.dir);
        let entry: Entry = serde_json::from_value(json!({ "fid": "f3", "dir": 0 })).unwrap();
        assert!(!entry.dir);
        let entry: Entry = serde_json::from_value(json!({ "fid": "f4" })).unwrap();
        assert!(!entry.dir);
    }

    #[test]
    fn share_file_encoding() {
        let entry: Entry = serde_json::from_value(json!({
            "fid": "abc", "file_name": "a.txt", "dir": false, "size": 12,
            "share_fid_token": "tok", "pdir_fid": "p1"
        }))
        .unwrap();
        let file = entry.into_share_file(&ShareSession { pwd_id: "p".into(), stoken: "s".into() });
        assert_eq!(file.fid, "abc:tok:p1");
        assert_eq!(file.name, "a.txt");
        assert_eq!(file.size, Some(12));
    }
}
