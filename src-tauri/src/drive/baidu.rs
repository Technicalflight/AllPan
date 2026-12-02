//! 百度网盘（网页版接口），凭据是 pan.baidu.com 页面请求里的完整 Cookie（旧账号是 BDUSS + STOKEN）。
//!
//! fid 就是文件的完整路径，根目录是 "/"；回收站里的文件用 fs_id 作为 fid。
//! 写操作要带页面变量 bdstoken，登录时获取一次。
//! 删除、移动、复制、回收站操作走异步任务接口，提交后轮询任务状态直到完成。
//! 上传流程：precreate（可能直接秒传）→ superfile2 逐块上传 → create 合并。

use std::collections::{BTreeMap, HashSet};
use std::io::SeekFrom;
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::Utc;
use md5::{Digest, Md5};
use percent_encoding::percent_decode_str;
use reqwest::{Client, RequestBuilder, header, multipart};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, ShareRecord,
    UploadCtx, UploadProgress, describe_failure, format_unix, now_time, public_url, share_session,
};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;

const API: &str = "https://pan.baidu.com";
const PCS: &str = "https://d.pcs.baidu.com";
const PAN_REFERER: &str = "https://pan.baidu.com/disk/main";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                  Chrome/120.0.0.0 Safari/537.36";
/// 下载地址会校验 User-Agent：开放平台的地址要求 "pan.baidu.com"，网页端的地址有时只认客户端或浏览器的，
/// 所以拿到地址后依次试这几个
const DOWNLOAD_UA: &str = "pan.baidu.com";
const DOWNLOAD_UAS: [&str; 3] =
    [DOWNLOAD_UA, "netdisk;7.42.0.5;PC;PC-Windows;10.0.22631;WindowsBaiduYunGuanJia", UA];
/// dlink 不可用时，按路径走 PCS 下载接口用的 app_id（网页端和 PC 客户端）
const PCS_APP_IDS: [&str; 2] = ["250528", "266719"];
/// 网页端请求都带的公共参数
const COMMON_QUERY: [(&str, &str); 3] = [("clienttype", "0"), ("app_id", "250528"), ("web", "1")];
const PAGE_SIZE: usize = 1000;
const TRASH_PAGE: usize = 100;
const SHARE_PAGE: usize = 100;
/// 下载分享文件时先转存到这个文件夹（网盘根目录下），每次一个子文件夹，下完删除
const SHARE_TEMP_DIR: &str = "AllPan临时";
const TASK_POLL: Duration = Duration::from_millis(500);
const TASK_TIMEOUT: Duration = Duration::from_secs(300);
const MB: u64 = 1024 * 1024;
/// 普通用户分块上限是 4 MB；超大文件按最多 1024 块放大（只有会员能传这么大的文件）
const BLOCK_SIZE: u64 = 4 * MB;
const MAX_BLOCKS: u64 = 1024;
/// 秒传校验用的文件开头长度
const SLICE_LEN: u64 = 256 * 1024;
const PART_TIMEOUT: Duration = Duration::from_secs(600);
const HASH_BUF: usize = 1 << 20;
const HASH_REPORT: u64 = 16 * MB;

pub struct Baidu {
    /// 账号 id：安全验证挑战按账号登记，短信验证对话框按它取回
    id: String,
    http: Client,
    cookie: String,
    bdstoken: String,
}

impl Baidu {
    pub async fn login(http: Client, account_id: String, credentials: &Credentials) -> Result<Self> {
        let cookie = build_cookie(credentials)?;
        let mut drive = Self { id: account_id, http, cookie, bdstoken: String::new() };
        let vars: TemplateVars =
            check(drive.get_raw("/api/gettemplatevariable", &[("fields", r#"["bdstoken","uk"]"#)]).await?)?;
        drive.bdstoken = vars
            .result
            .bdstoken
            .filter(|t| !t.is_empty())
            .ok_or_else(|| AppError::Auth("没有拿到 bdstoken，请确认 Cookie 是否完整".into()))?;
        Ok(drive)
    }

    fn request(&self, builder: RequestBuilder) -> RequestBuilder {
        builder
            .header(header::COOKIE, self.cookie_with_verify())
            .header(header::USER_AGENT, UA)
            .header(header::REFERER, PAN_REFERER)
            .query(&COMMON_QUERY)
    }

    /// 安全验证通过后 passport 下发的会话 Cookie 是敏感操作的放行凭证，要并回请求。
    /// 规则：新名字直接加入；已有名字里只覆盖 BDCLND（验证凭证一族），
    /// BDUSS/STOKEN 等保持原值，避免 passport 侧的会话换血弄坏网盘登录态
    fn cookie_with_verify(&self) -> String {
        match crate::baidu_verify::verified_cookies(&self.id) {
            None => self.cookie.clone(),
            Some(extra) => {
                let (merged, changed) = merge_cookie_line(&self.cookie, &extra);
                if !changed.is_empty() {
                    eprintln!("[allpan] 百度请求并入验证会话 Cookie：{}", changed.join(","));
                }
                merged
            }
        }
    }

    /// 返回原始 JSON，由调用方检查 errno
    async fn get_raw(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let value = read(self.request(self.http.get(format!("{API}{path}"))).query(query)).await?;
        // 任何接口撞上风控（132/31034）都在这里登记验证挑战，前端据此弹短信验证；
        // gettemplatevariable 本身是取挑战令牌的接口，排除掉防递归
        if matches!(errno_of(&value), 132 | 31034) && path != "/api/gettemplatevariable" {
            self.capture_challenge(&value).await;
        }
        Ok(value)
    }

    async fn post_raw(&self, path: &str, query: &[(&str, &str)], form: &[(&str, &str)]) -> Result<Value> {
        let request = self
            .request(self.http.post(format!("{API}{path}")))
            .query(query)
            .query(&[("bdstoken", self.bdstoken.as_str())])
            .form(form);
        let value = read(request).await?;
        if matches!(errno_of(&value), 132 | 31034) {
            self.capture_challenge(&value).await;
        }
        Ok(value)
    }

    /// 返回 (路径, 是否已存在)；同名的已存在时返回它的路径
    async fn make_folder(&self, parent_fid: &str, name: &str) -> Result<(String, bool)> {
        let path = join(dir_path(parent_fid)?, name);
        let value = self
            .post_raw(
                "/api/create",
                &[("a", "commit")],
                &[("path", &path), ("isdir", "1"), ("rtype", "0"), ("block_list", "[]")],
            )
            .await?;
        match errno_of(&value) {
            // 返回的路径以服务端为准
            0 => {
                let created = value.get("path").and_then(Value::as_str).filter(|p| !p.is_empty());
                Ok((created.map_or(path, str::to_owned), false))
            }
            -8 => Ok((path, true)),
            errno => {
                log_failure("api/create", &value);
                Err(errno_error(errno, &value))
            }
        }
    }

    /// 每个候选地址依次配 DOWNLOAD_UAS 请求第一个字节，返回第一个被接受的地址和请求头；不会把文件下下来
    async fn probe_download(&self, candidates: &[(String, String)]) -> Result<(String, Vec<(&'static str, String)>)> {
        let mut last = String::new();
        for (label, url) in candidates {
            for ua in DOWNLOAD_UAS {
                let sent = self
                    .http
                    .get(url)
                    .header(header::USER_AGENT, ua)
                    .header(header::COOKIE, &self.cookie)
                    .header(header::RANGE, "bytes=0-0")
                    .send()
                    .await;
                let response = match sent {
                    Ok(response) => response,
                    Err(e) => {
                        last = e.to_string();
                        eprintln!("[allpan] 百度网盘下载请求失败（{label}，User-Agent: {ua}）：{last}");
                        continue;
                    }
                };
                let status = response.status();
                if status.is_success() {
                    eprintln!("[allpan] 百度网盘下载使用 {label}（User-Agent: {ua}）");
                    return Ok((url.clone(), download_headers(ua, &self.cookie)));
                }
                let body = response.text().await.unwrap_or_default();
                last = describe_failure(status, &body);
                eprintln!("[allpan] 百度网盘下载被拒绝（{label}，User-Agent: {ua}）：{last}");
            }
        }
        Err(AppError::Api(format!("百度网盘拒绝了下载请求（{last}）")))
    }

    /// 文件的 fs_id 等信息，dlink 为真时同时返回下载地址
    async fn metas(&self, paths: &[&str], dlink: bool) -> Result<Vec<Meta>> {
        let target = json!(paths).to_string();
        let mut query = vec![("target", target.as_str())];
        if dlink {
            query.push(("dlink", "1"));
        }
        let value = self.get_raw("/api/filemetas", &query).await?;
        let errno = errno_of(&value);
        if errno != 0 {
            log_failure("filemetas", &value);
            return Err(errno_error(errno, &value));
        }
        let result: Metas = serde_json::from_value(value)?;
        let metas = if result.info.is_empty() { result.list } else { result.info };
        if metas.len() < paths.len() {
            return Err(AppError::Api("文件不存在或已被删除，请刷新后重试".into()));
        }
        Ok(metas)
    }

    async fn transfer(&self, opera: &str, label: &str, fids: &[String], target_fid: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let dest = dir_path(target_fid)?;
        // 复制时同名自动改名，移动时同名报错
        let ondup = if opera == "copy" { "newcopy" } else { "fail" };
        let mut list = Vec::with_capacity(fids.len());
        for fid in fids {
            let path = file_path(fid)?;
            if dest == path || dest.starts_with(&format!("{path}/")) {
                return Err(AppError::Invalid(format!("不能把文件夹{label}到它自己里面")));
            }
            list.push(json!({ "path": path, "dest": dest, "newname": basename(path), "ondup": ondup }));
        }
        self.filemanager(opera, Value::Array(list)).await
    }

    async fn filemanager(&self, opera: &str, filelist: Value) -> Result<()> {
        let filelist = filelist.to_string();
        let value = self
            .post_raw(
                "/api/filemanager",
                &[("opera", opera), ("async", "2"), ("onnest", "fail")],
                &[("filelist", &filelist)],
            )
            .await?;
        self.run_task(value).await
    }

    /// 回收站的恢复 / 彻底删除，fids 是 fs_id
    async fn recycle(&self, op: &str, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        // 短信验证通过后要先向业务后端登记（sapi_auth 握手，网页端在重试前必调），
        // 不登记的话重试还是会被 132 拦下
        if crate::baidu_verify::handshake_pending(&self.id) {
            let value = self
                .get_raw("/api/report/user", &[("action", "sapi_auth")])
                .await?;
            let errno = errno_of(&value);
            crate::baidu_verify::mark_handshake_done(&self.id);
            if errno == 0 {
                eprintln!("[allpan] 百度安全验证握手完成（sapi_auth）");
            } else {
                eprintln!("[allpan] 百度安全验证握手返回 errno {errno}：{value}");
            }
        }
        let ids = fids
            .iter()
            .map(|fid| fid.parse::<u64>().map_err(|_| AppError::Invalid(format!("无效的文件标识：{fid}"))))
            .collect::<Result<Vec<_>>>()?;
        let list = json!(ids).to_string();
        // 网页端抓包里还原和彻底删除都用 fidlist（之前 132 风控先于参数校验拒绝，
        // 把 delete 的参数错误挡住了，误以为两者参数名不对称）
        let value = self
            .post_raw(&format!("/api/recycle/{op}"), &[("async", "1")], &[("fidlist", &list)])
            .await?;
        if errno_of(&value) != 0 {
            eprintln!(
                "[allpan] 百度回收站 {op} 被拒：{}",
                serde_json::to_string(&value).unwrap_or_default().chars().take(300).collect::<String>()
            );
        }
        self.run_task(value).await
    }

    /// 检查提交结果；返回了异步任务时等它完成
    async fn run_task(&self, value: Value) -> Result<()> {
        let errno = errno_of(&value);
        if errno != 0 {
            // 132/31034 的挑战登记已在 post_raw 里做过
            return Err(errno_error(errno, &value));
        }
        match task_id(&value) {
            Some(id) => self.wait_task(&id).await,
            None => Ok(()),
        }
    }

    async fn wait_task(&self, taskid: &str) -> Result<()> {
        let started = Instant::now();
        loop {
            tokio::time::sleep(TASK_POLL).await;
            let value = self.get_raw("/share/taskquery", &[("taskid", taskid)]).await?;
            let errno = errno_of(&value);
            if errno != 0 {
                // 风控挑战已在 get_raw 里登记
                return Err(errno_error(errno, &value));
            }
            match value.get("status").and_then(Value::as_str) {
                Some("success") => return Ok(()),
                Some("failed") => {
                    let task_errno = value.get("task_errno").and_then(Value::as_i64).filter(|&e| e != 0).unwrap_or(12);
                    // 具体哪一项失败在 list 里，格式与 filemanager 返回的 info 相同
                    let detail = json!({ "info": value.get("list").cloned().unwrap_or(Value::Null) });
                    return Err(errno_error(task_errno, if task_errno == 12 { &detail } else { &value }));
                }
                _ if started.elapsed() > TASK_TIMEOUT => {
                    return Err(AppError::Api("操作仍在后台进行，请稍后刷新查看结果".into()));
                }
                _ => {}
            }
        }
    }

    /// 风控（132 安全验证 / 31034 风控拦截）时拿一次性 forceverify 令牌登记给 baidu_verify。
    /// 响应本身不带 authtoken（只有 authwidget 的 saferand/safesign）——网页端是
    /// 触发验证时调 /api/gettemplatevariable?fields=["token"] 取的（页面内嵌 yunData.token 同源），
    /// 我们用同一接口 + 已有会话 Cookie 即可拿到，走应用内短信验证
    async fn capture_challenge(&self, value: &Value) {
        let errno = errno_of(value);
        if errno != 132 && errno != 31034 {
            return;
        }
        let token = match self.forceverify_token().await {
            Ok(token) => token,
            Err(e) => {
                eprintln!("[allpan] 百度安全验证：获取 forceverify 令牌失败：{e}，只能走浏览器验证");
                return;
            }
        };
        crate::baidu_verify::save_challenge(&self.id, &token, cookie_pairs(&self.cookie));
        eprintln!("[allpan] 百度安全验证：已登记挑战令牌，等待短信验证");
    }

    /// forceverify 的一次性令牌；token 字段和 bdstoken 同属 gettemplatevariable
    async fn forceverify_token(&self) -> Result<String> {
        // 不走 get_raw（它会把风控 errno 重新送回 capture_challenge，形成 async 递归），
        // 这里直接裸请求同一个接口
        let value = read(
            self.request(self.http.get(format!("{API}/api/gettemplatevariable")))
                .query(&[("fields", r#"["token"]"#)]),
        )
        .await?;
        let vars: TemplateVars = check(value)?;
        vars.result
            .token
            .filter(|t| !t.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到安全验证令牌（result.token 为空）".into()))
    }
}

/// 分享链接相关：提取码验证 → 列出分享内容 → 转存到自己的网盘
impl Baidu {
    /// 新鲜的 bdstoken（gettemplatevariable 直读，不走 get_raw）；拿不到回落登录时缓存的
    async fn fresh_bdstoken(&self) -> String {
        let value = read(
            self.request(self.http.get(format!("{API}/api/gettemplatevariable")))
                .query(&[("fields", r#"["bdstoken"]"#)]),
        )
        .await;
        match value {
            Ok(value) => value
                .get("result")
                .and_then(|r| r.get("bdstoken"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| self.bdstoken.clone()),
            Err(_) => self.bdstoken.clone(),
        }
    }

    /// 访问别人的分享：带上分享页的 Referer，以及验证提取码后得到的 BDCLND
    fn share_request(&self, builder: RequestBuilder, surl: &str, randsk: &str) -> RequestBuilder {
        let bdclnd = format!("BDCLND={randsk}");
        let mut cookie: Vec<&str> = self
            .cookie
            .split(';')
            .map(str::trim)
            .filter(|pair| !pair.is_empty() && !pair.starts_with("BDCLND="))
            .collect();
        if !randsk.is_empty() {
            cookie.push(&bdclnd);
        }
        builder
            .header(header::COOKIE, cookie.join("; "))
            .header(header::USER_AGENT, UA)
            .header(header::REFERER, format!("https://pan.baidu.com/s/1{surl}"))
            .query(&COMMON_QUERY)
    }

    /// 返回 randsk（URL 编码形式），后续请求作为 BDCLND 和 sekey 使用
    async fn verify_share(&self, surl: &str, password: &str) -> Result<String> {
        let request = self
            .share_request(self.http.post(format!("{API}/share/verify")), surl, "")
            .query(&[("surl", surl), ("bdstoken", self.bdstoken.as_str())])
            .form(&[("pwd", password), ("vcode", ""), ("vcode_str", "")]);
        let value = read(request).await?;
        match errno_of(&value) {
            0 => value
                .get("randsk")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| AppError::Api("提取码验证通过，但没有拿到访问凭据".into())),
            -9 => Err(AppError::Invalid("提取码错误".into())),
            -62 | -63 => Err(AppError::Api("提取码尝试次数过多，请稍后再试".into())),
            errno => Err(errno_error(errno, &value)),
        }
    }

    /// dir 为空表示分享根目录
    async fn list_share_dir(&self, surl: &str, randsk: &str, dir: &str) -> Result<(ShareMeta, Vec<DriveFile>)> {
        let sekey = percent_decode_str(randsk).decode_utf8_lossy().into_owned();
        let num = SHARE_PAGE.to_string();
        let root = if dir.is_empty() { "1" } else { "0" };
        let mut meta = ShareMeta::default();
        let mut files = Vec::new();
        for page in 1u32.. {
            super::check_page(page as usize)?;
            let page_text = page.to_string();
            let mut query = vec![
                ("method", "list"),
                ("shorturl", surl),
                ("page", page_text.as_str()),
                ("num", num.as_str()),
                ("root", root),
                ("dir", if dir.is_empty() { "/" } else { dir }),
            ];
            if !sekey.is_empty() {
                query.push(("sekey", sekey.as_str()));
            }
            let request = self.share_request(self.http.get(format!("{API}/rest/2.0/xpan/share")), surl, randsk);
            let value = read(request.query(&query)).await?;
            let errno = errno_of(&value);
            if errno != 0 {
                if randsk.is_empty() {
                    return Err(AppError::Invalid("该分享需要提取码，或者分享已失效".into()));
                }
                return Err(errno_error(errno, &value));
            }
            if page == 1 {
                meta = ShareMeta {
                    title: value.get("title").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    share_id: id_of(value.get("share_id")),
                    uk: id_of(value.get("uk")),
                };
            }
            let list = value.get("list").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            files.extend(list.iter().filter_map(share_entry));
            if list.len() < SHARE_PAGE {
                break;
            }
        }
        Ok((meta, files))
    }

    /// 转存分享里的文件（fs_id）到自己网盘的 target 目录，同名时自动改名；
    /// 返回第一个文件转存后的路径（接口没给时为 None）
    async fn transfer_share(&self, s: &ShareSession, ids: &[u64], target: &str) -> Result<Option<String>> {
        if s.share_id.is_empty() || s.uk.is_empty() {
            return Err(AppError::Api("没有拿到分享信息，无法保存".into()));
        }
    let sekey = percent_decode_str(&s.randsk).decode_utf8_lossy().into_owned();
    // fsidlist 必须是字符串数组，数字数组会被当成参数错误
    let fsidlist = json!(ids.iter().map(u64::to_string).collect::<Vec<_>>()).to_string();
        let request = self
            .share_request(self.http.post(format!("{API}/share/transfer")), &s.surl, &s.randsk)
            .header(header::ORIGIN, "https://pan.baidu.com")
            .query(&[
                ("shareid", s.share_id.as_str()),
                ("from", s.uk.as_str()),
                ("sekey", sekey.as_str()),
                ("ondup", "newcopy"),
                ("channel", "chunlei"),
                ("bdstoken", self.bdstoken.as_str()),
            ])
            .form(&[("fsidlist", fsidlist.as_str()), ("path", target)]);
        let value = read(request).await?;
        let errno = errno_of(&value);
        if errno != 0 {
            log_failure("share/transfer", &value);
            return Err(errno_error(errno, &value));
        }
        let saved = value
            .pointer("/extra/list/0/to")
            .and_then(Value::as_str)
            .filter(|p| p.starts_with('/'))
            .map(str::to_owned);
        if let Some(id) = task_id(&value) {
            self.wait_task(&id).await?;
        }
        Ok(saved)
    }

    /// 网盘根目录下 SHARE_TEMP_DIR 里的一个新子文件夹，转存后的文件名不会因为重名被改掉
    async fn temp_folder(&self) -> Result<(String, String)> {
        let (base, _) = self.make_folder("/", SHARE_TEMP_DIR).await?;
        let folder = self.make_folder(&base, &Uuid::new_v4().simple().to_string()).await?.0;
        Ok((base, folder))
    }

    async fn remove_temp(&self, path: &str) {
        if let Err(e) = self.delete(&[path.to_owned()]).await {
            eprintln!("[allpan] 删除百度网盘临时文件失败（{path}）：{e}");
        }
    }

    /// 之前的尝试可能转存成功但清理失败，在 SHARE_TEMP_DIR 的子文件夹里找同名文件
    async fn find_leftover(&self, base: &str, name: &str) -> Option<(String, String)> {
        let folders = self.list(base).await.ok()?;
        for folder in folders.into_iter().filter(|f| f.is_dir) {
            let files = self.list(&folder.fid).await.ok()?;
            if let Some(found) = files.into_iter().find(|f| !f.is_dir && f.name == name) {
                return Some((join(&folder.fid, &found.name), folder.fid));
            }
        }
        None
    }
}

/// 上传相关
impl Baidu {
    /// 计算校验值并创建上传会话；None 表示秒传成功
    async fn begin_upload(
        &self,
        path: &str,
        local: &LocalFile<'_>,
        ctx: &UploadCtx,
    ) -> Result<Option<UploadSession>> {
        let block_size = block_size_for(local.size);
        let hashes = hash_file(local, block_size, ctx).await?;
        let block_list = json!(hashes.blocks).to_string();
        let size = local.size.to_string();
        let mtime = local.mtime.map(|m| m.to_string());
        let mut form = vec![
            ("path", path),
            ("size", size.as_str()),
            ("isdir", "0"),
            ("autoinit", "1"),
            // 同名时自动改名，不覆盖
            ("rtype", "1"),
            ("block_list", block_list.as_str()),
            ("content-md5", hashes.content_md5.as_str()),
            ("slice-md5", hashes.slice_md5.as_str()),
        ];
        if let Some(m) = &mtime {
            form.push(("local_mtime", m));
        }
        let pre: Precreate = check(self.post_raw("/api/precreate", &[], &form).await?)?;
        if pre.return_type == 2 {
            return Ok(None);
        }
        let uploadid = pre
            .uploadid
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到上传会话".into()))?;
        let count = hashes.blocks.len() as u32;
        // block_list 是还需要上传的分块序号；为空时全部上传
        let needed: HashSet<u32> = pre.block_list.into_iter().filter(|&n| n < count).collect();
        let done = if needed.is_empty() { Vec::new() } else { (0..count).filter(|n| !needed.contains(n)).collect() };
        let session = UploadSession {
            path: path.to_owned(),
            uploadid,
            block_size,
            size: local.size,
            mtime: local.mtime,
            blocks: hashes.blocks,
            done,
        };
        (ctx.checkpoint)(Some(serde_json::to_value(&session)?));
        Ok(Some(session))
    }

    /// 逐块上传，每传完一块记一次续传信息
    async fn send_blocks(&self, src: &Path, session: &mut UploadSession, ctx: &UploadCtx) -> Result<()> {
        let count = session.blocks.len() as u32;
        let (total, block_size) = (session.size, session.block_size);
        let len = move |n: u32| block_len(total, block_size, n);
        let mut done: u64 = session.done.iter().filter(|&&n| n < count).map(|&n| len(n)).sum();
        (ctx.progress)(UploadProgress::Uploading(done));
        let mut file = fs::File::open(src).await?;
        for n in 0..count {
            if session.done.contains(&n) {
                continue;
            }
            if ctx.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let size = len(n);
            let mut buf = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(u64::from(n) * block_size)).await?;
            file.read_exact(&mut buf).await?;
            self.put_block(session, n, buf, &ctx.cancel).await?;
            session.done.push(n);
            done += size;
            (ctx.progress)(UploadProgress::Uploading(done));
            (ctx.checkpoint)(Some(serde_json::to_value(&*session)?));
        }
        Ok(())
    }

    async fn put_block(&self, session: &UploadSession, n: u32, buf: Vec<u8>, cancel: &CancellationToken) -> Result<()> {
        let partseq = n.to_string();
        let form = multipart::Form::new().part("file", multipart::Part::bytes(buf).file_name("blob"));
        let request = self
            .request(self.http.post(format!("{PCS}/rest/2.0/pcs/superfile2")))
            .query(&[
                ("method", "upload"),
                ("channel", "chunlei"),
                ("path", session.path.as_str()),
                ("uploadid", session.uploadid.as_str()),
                ("uploadsign", "0"),
                ("partseq", partseq.as_str()),
            ])
            .timeout(PART_TIMEOUT)
            .multipart(form);
        let value = tokio::select! {
            value = read(request) => value?,
            () = cancel.cancelled() => return Err(AppError::Cancelled),
        };
        match errno_of(&value) {
            0 => Ok(()),
            errno => Err(AppError::Api(format!("上传第 {} 块失败：{}", n + 1, errno_message(errno, &value)))),
        }
    }

    async fn finish_upload(&self, session: &UploadSession) -> Result<()> {
        let block_list = json!(session.blocks).to_string();
        let size = session.size.to_string();
        let mtime = session.mtime.map(|m| m.to_string());
        let mut form = vec![
            ("path", session.path.as_str()),
            ("size", size.as_str()),
            ("isdir", "0"),
            ("rtype", "1"),
            ("uploadid", session.uploadid.as_str()),
            ("block_list", block_list.as_str()),
        ];
        if let Some(m) = &mtime {
            form.push(("local_mtime", m));
        }
        let value = self.post_raw("/api/create", &[], &form).await?;
        match errno_of(&value) {
            0 => Ok(()),
            errno => Err(errno_error(errno, &value)),
        }
    }
}

#[async_trait]
impl Drive for Baidu {
    /// 连接开太多容易被判定为异常下载
    fn max_connections(&self) -> usize {
        16
    }

    async fn quota(&self) -> Result<Quota> {
        let quota: QuotaInfo = check(self.get_raw("/api/quota", &[("checkfree", "1"), ("checkexpire", "1")]).await?)?;
        Ok(Quota { used: quota.used, total: quota.total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let dir = dir_path(fid)?;
        let num = PAGE_SIZE.to_string();
        let mut files = Vec::new();
        for page in 1u32.. {
            super::check_page(page as usize)?;
            let page = page.to_string();
            let query = [
                ("dir", dir),
                ("order", "name"),
                ("desc", "0"),
                ("showempty", "0"),
                ("page", page.as_str()),
                ("num", num.as_str()),
            ];
            let result: ListPage = check(self.get_raw("/api/list", &query).await?)?;
            let count = result.list.len();
            files.extend(result.list.into_iter().map(Entry::into_file));
            if count < PAGE_SIZE {
                break;
            }
        }
        Ok(files)
    }

    async fn search(&self, keyword: &str) -> Result<Vec<DriveFile>> {
        let num = super::SEARCH_LIMIT.to_string();
        let query = [("key", keyword), ("dir", "/"), ("recursion", "1"), ("page", "1"), ("num", num.as_str())];
        let result: ListPage = check(self.get_raw("/api/search", &query).await?)?;
        Ok(result.list.into_iter().map(Entry::into_file).collect())
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let (path, exist) = self.make_folder(parent_fid, name).await?;
        if exist {
            return Err(AppError::Invalid("已存在同名文件或文件夹".into()));
        }
        let name = basename(&path).to_owned();
        Ok(DriveFile { fid: path, name, is_dir: true, size: None, time: Some(now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let path = file_path(fid)?;
        self.filemanager("rename", json!([{ "path": path, "newname": name }])).await
    }

    /// 百度网盘删除的文件会进回收站
    async fn delete(&self, fids: &[String]) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let paths = fids.iter().map(|fid| file_path(fid)).collect::<Result<Vec<_>>>()?;
        self.filemanager("delete", json!(paths)).await
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let path = file_path(fid)?;
        let meta = self
            .metas(&[path], true)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Api("文件不存在或已被删除".into()))?;
        if meta.isdir == 1 {
            return Err(AppError::Invalid("文件夹不能直接下载".into()));
        }
        // 网页端给的 dlink 有时会报 sign error，再准备几个按路径直接下载的 PCS 地址作为备选
        let dlink = meta.dlink.filter(|u| !u.is_empty());
        if let Some(url) = &dlink {
            public_url(url)?;
        }
        let mut candidates: Vec<(String, String)> = dlink.into_iter().map(|url| ("dlink".to_owned(), url)).collect();
        for app_id in PCS_APP_IDS {
            candidates.push((format!("PCS app_id={app_id}"), pcs_download_url(path, app_id)?));
        }
        // 下载地址会跳转到其他域名，reqwest 跳转到别的域名时会自动去掉 Cookie
        let (url, headers) = match meta.size {
            Some(0) => (candidates.swap_remove(0).1, download_headers(DOWNLOAD_UA, &self.cookie)),
            _ => self.probe_download(&candidates).await?,
        };
        Ok(DownloadLink { url, size: meta.size, headers })
    }

    /// 同名的文件夹已存在时直接使用（若同名的是文件，后续上传会报错）
    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        Ok(self.make_folder(parent_fid, name).await?.0)
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let path = join(dir_path(parent_fid)?, name);
        let meta = fs::metadata(src).await?;
        let local = LocalFile { path: src, size: meta.len(), mtime: modified_secs(&meta) };

        let previous = ctx
            .resume
            .clone()
            .and_then(|v| serde_json::from_value::<UploadSession>(v).ok())
            .filter(|s| s.matches(&path, &local));
        if let Some(mut session) = previous {
            let resumed = async {
                self.send_blocks(src, &mut session, &ctx).await?;
                self.finish_upload(&session).await
            }
            .await;
            match resumed {
                // 上传会话过期等接口错误，丢掉续传信息从头再来；网络错误和暂停保留续传信息
                Err(AppError::Api(e)) => {
                    eprintln!("[allpan] 百度网盘续传失败，重新上传：{e}");
                    (ctx.checkpoint)(None);
                }
                other => return other,
            }
        }

        let Some(mut session) = self.begin_upload(&path, &local, &ctx).await? else {
            // 秒传成功
            return Ok(());
        };
        self.send_blocks(src, &mut session, &ctx).await?;
        self.finish_upload(&session).await
    }

    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        if fids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        let period = options.expire_days.unwrap_or(0);
        if !matches!(period, 0 | 1 | 7 | 30 | 365) {
            return Err(AppError::Invalid("百度网盘的分享有效期只能是 1、7、30、365 天或永久".into()));
        }
        let paths = fids.iter().map(|fid| file_path(fid)).collect::<Result<Vec<_>>>()?;
        let ids: Vec<u64> = self.metas(&paths, false).await?.iter().map(|m| m.fs_id).collect();
        let pwd = options.password.clone().unwrap_or_default();
        let fid_list = json!(ids).to_string();
        let period_text = period.to_string();
        let form = [
            // 4 表示带提取码的私密分享，0 表示公开分享
            ("schannel", if pwd.is_empty() { "0" } else { "4" }),
            ("channel_list", "[]"),
            ("period", period_text.as_str()),
            ("pwd", pwd.as_str()),
            ("fid_list", fid_list.as_str()),
        ];
        let created: ShareSet = check(self.post_raw("/share/set", &[("channel", "chunlei")], &form).await?)?;
        let url = created
            .link
            .or(created.shorturl)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到分享链接".into()))?;
        let expires_at =
            (period > 0).then(|| format_unix(Utc::now().timestamp() + i64::from(period) * 86_400)).flatten();
        Ok(ShareLink { url, password: (!pwd.is_empty()).then_some(pwd), expires_at, warning: None })
    }

    /// 我创建的分享：GET /share/record（与 share/set 同族的 cookie 会话）。
    /// 端点来自公开资料、尚未实测：字段对不上时报「响应无法识别」，不影响其他网盘
    async fn list_my_shares(&self) -> Result<Vec<ShareRecord>> {
        let mut records = Vec::new();
        for page in 1u32.. {
            super::check_page(page as usize)?;
            let p = page.to_string();
            let query = [("p", p.as_str()), ("order", "ctime"), ("desc", "1"), ("clienttype", "web")];
            let value: serde_json::Value = check(self.get_raw("/share/record", &query).await?)?;
            let list = value
                .get("list")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| AppError::Api("分享列表响应无法识别（没有 list 字段）".into()))?;
            for entry in list {
                let share_id = entry
                    .get("shareId")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
                    .to_string();
                // 标题取值链：typicalPath → shareFor/title → items[0].server_filename。
                // 部分记录（已过期/源文件已删）的 typicalPath 是状态文案而非路径，
                // 多字段回退尽量显示出分享过的真实文件名
                let title = ["typicalPath", "shareFor", "title"]
                    .iter()
                    .find_map(|key| {
                        entry.get(*key).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        entry
                            .get("items")
                            .and_then(serde_json::Value::as_array)
                            .and_then(|items| items.first())
                            .and_then(|item| item.get("server_filename"))
                            .and_then(serde_json::Value::as_str)
                    })
                    .unwrap_or_default()
                    .trim_start_matches('/')
                    .to_owned();
                let created = entry
                    .get("ctime")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(format_unix);
                let expire_days = entry.get("expiredays").and_then(serde_json::Value::as_i64);
                let password = entry
                    .get("pwd")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                records.push(ShareRecord { share_id, title, url: String::new(), created, expire_days, password });
            }
            if list.len() < 100 {
                break;
            }
        }
        Ok(records)
    }

    /// 取消分享。已按网页版抓包校准（2026-11-29）：
    /// POST /share/cancel，表单 `shareid_list=[数字,数字]`（参数名全小写、值是不带
    /// 引号的数字数组），bdstoken 在 query，clienttype=0，Referer 为分享管理页
    async fn cancel_shares(&self, share_ids: &[String]) -> Result<()> {
        if share_ids.is_empty() {
            return Ok(());
        }
        let bdstoken = self.fresh_bdstoken().await;
        let ids = json!(share_ids.iter().filter_map(|s| s.parse::<i64>().ok()).collect::<Vec<_>>()).to_string();
        let value = read(
            self.request(self.http.post(format!("{API}/share/cancel")))
                .query(&[
                    ("bdstoken", bdstoken.as_str()),
                    ("channel", "chunlei"),
                    ("clienttype", "0"),
                    ("web", "1"),
                ])
                .header(reqwest::header::REFERER, "https://pan.baidu.com/share/manage")
                .form(&[("shareid_list", ids.as_str())]),
        )
        .await?;
        // 风控拦截（132/31034）照常登记验证挑战
        if matches!(errno_of(&value), 132 | 31034) {
            self.capture_challenge(&value).await;
        }
        let _: serde_json::Value = check(value)?;
        Ok(())
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.transfer("move", "移动", fids, target_fid).await
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.transfer("copy", "复制", fids, target_fid).await
    }

    /// 接口不返回删除时间，time 用的是文件的修改时间
    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        let num = TRASH_PAGE.to_string();
        let mut files = Vec::new();
        for page in 1u32.. {
            super::check_page(page as usize)?;
            let page = page.to_string();
            let query = [("page", page.as_str()), ("num", num.as_str()), ("order", "time"), ("desc", "1")];
            let result: TrashPage = check(self.get_raw("/api/recycle/list", &query).await?)?;
            let count = result.list.len();
            files.extend(result.list.into_iter().map(TrashEntry::into_file));
            if count < TRASH_PAGE {
                break;
            }
        }
        Ok(files)
    }

    async fn restore(&self, fids: &[String]) -> Result<()> {
        self.recycle("restore", fids).await
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        self.recycle("delete", fids).await
    }

    async fn empty_trash(&self) -> Result<()> {
        // /api/recycle/clear 的参数对不上（errno 132），改走和恢复同族的逐项删除：
        // 先列出回收站里的全部 fs_id，再一次性提交删除
        let all = self.list_trash().await?;
        let ids: Vec<String> = all.into_iter().map(|f| f.fid).collect();
        self.recycle("delete", &ids).await
    }

    async fn open_share(&self, share_id: &str, password: Option<&str>) -> Result<OpenedShare> {
        let randsk = match password {
            Some(p) => self.verify_share(share_id, p).await?,
            None => String::new(),
        };
        let (meta, files) = self.list_share_dir(share_id, &randsk, "").await?;
        let title = Some(basename(&meta.title))
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .or_else(|| files.first().map(|f| f.name.clone()))
            .unwrap_or_else(|| share_id.to_owned());
        let session = ShareSession { surl: share_id.to_owned(), randsk, share_id: meta.share_id, uk: meta.uk };
        Ok(OpenedShare { title, session: serde_json::to_string(&session)?, root: String::new() })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        // 文件夹的 fid 是 "{fs_id}:{路径}"，列目录用路径
        let dir = dir.split_once(':').map_or(dir, |(_, path)| path);
        Ok(self.list_share_dir(&s.surl, &s.randsk, dir).await?.1)
    }

    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        if s.share_id.is_empty() || s.uk.is_empty() {
            return Err(AppError::Api("没有拿到分享信息，无法保存".into()));
        }
        let target = dir_path(target_fid)?;
        let ids = fids
            .iter()
            .map(|fid| {
                let id = fid.split_once(':').map_or(fid.as_str(), |(id, _)| id);
                id.parse::<u64>().map_err(|_| AppError::Invalid(format!("无效的文件标识：{fid}")))
            })
            .collect::<Result<Vec<_>>>()?;
        if ids.is_empty() {
            return Ok(());
        }
        self.transfer_share(&s, &ids, target).await?;
        Ok(())
    }

    /// 百度网盘不能直接下载别人分享的文件：先转存到临时文件夹，拿到下载地址，下载结束后删除
    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let invalid = || AppError::Invalid(format!("无效的文件标识：{fid}"));
        let (id, path) = fid.split_once(':').ok_or_else(invalid)?;
        let id = id.parse::<u64>().map_err(|_| invalid())?;
        // 建不了临时文件夹时退回根目录，这时只删转存的那个文件
        let (base, folder) = match self.temp_folder().await {
            Ok((b, f)) => Some((b, f)),
            Err(e) => {
                eprintln!("[allpan] 创建百度网盘临时文件夹失败，改为转存到根目录：{e}");
                None
            }
        }
        .map_or((None, None), |(b, f)| (Some(b), Some(f)));
        let name = basename(path);
        let target = folder.as_deref().unwrap_or("/");
        // (转存后的文件路径, 要删除的临时文件夹)；转存到根目录时只删文件本身
        let (saved, cleanup_folder) = match self.transfer_share(&s, &[id], target).await {
            Ok(saved) => (saved, folder.clone()),
            Err(e) if e.to_string().contains("文件已存在") => {
                // 之前的尝试可能转存成功但清理失败，找到那份旧副本直接复用
                let leftover = match base.as_deref() {
                    Some(b) => self.find_leftover(b, name).await,
                    None => None,
                };
                match leftover {
                    Some((copy, old_folder)) => {
                        eprintln!("[allpan] 复用之前转存的 {copy}");
                        (Some(copy), Some(old_folder))
                    }
                    None => {
                        if let Some(dir) = &folder {
                            self.remove_temp(dir).await;
                        }
                        return Err(step("转存到自己的网盘", e));
                    }
                }
            }
            Err(e) => {
                if let Some(dir) = &folder {
                    self.remove_temp(dir).await;
                }
                return Err(step("转存到自己的网盘", e));
            }
        };
        // 接口没返回转存后的路径时，只有在专用的临时文件夹里才能按原文件名推出来；
        // 根目录里可能有同名文件，不能猜，也不能删
        let Some(copy) = saved.or_else(|| folder.as_deref().map(|dir| join(dir, name))) else {
            eprintln!("[allpan] 百度网盘转存到根目录后没有返回文件位置，请手动删除根目录里转存的「{name}」");
            return Err(AppError::Api("转存后没有拿到文件位置".into()));
        };
        // 转存到根目录时只删那个文件；旧副本还在它的临时文件夹里，删整个文件夹
        let cleanup = cleanup_folder.unwrap_or_else(|| copy.clone());
        match self.download_link(&copy).await {
            Ok(link) => Ok(ShareDownload { link, cleanup: Some(cleanup) }),
            Err(e) => {
                self.remove_temp(&cleanup).await;
                Err(step("获取下载地址", e))
            }
        }
    }
}

async fn read(request: RequestBuilder) -> Result<Value> {
    let response = request.send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        if status.is_success() {
            // 登录失效时部分接口会返回网页而不是 JSON
            AppError::Api("百度网盘返回了无法识别的内容，可能是登录已失效".into())
        } else {
            AppError::Api(format!("百度网盘请求失败（HTTP {status}）"))
        }
    })
}

fn check<T: DeserializeOwned>(value: Value) -> Result<T> {
    match errno_of(&value) {
        0 => Ok(serde_json::from_value(value)?),
        errno => Err(errno_error(errno, &value)),
    }
}

fn errno_of(value: &Value) -> i64 {
    match value.get("errno").or_else(|| value.get("error_code")) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(-1),
        Some(Value::String(s)) => s.parse().unwrap_or(-1),
        _ => 0,
    }
}

fn errno_error(errno: i64, value: &Value) -> AppError {
    if errno == -6 {
        return AppError::Auth("百度网盘不认这份 Cookie，请在已登录的 pan.baidu.com 页面重新复制完整 Cookie".into());
    }
    // errno 132（安全验证）/ 31034（风控拦截）都会驱动层登记验证挑战，前端收到
    // 这类错误（消息含「安全验证」）会弹出短信验证对话框（passport getapi → send → check），
    // 通过后重试原操作即可放行；没有绑定手机等场景回退到网页版操作
    if errno == 132 || errno == 31034 {
        return AppError::Api(
            "百度触发了安全验证（风控）：请在弹出的对话框中完成短信验证码校验，通过后重试；\
             若没有可用的验证方式，请稍后在网页版 pan.baidu.com 操作或重新登录"
                .into(),
        );
    }
    AppError::Api(errno_message(errno, value))
}

fn errno_message(errno: i64, value: &Value) -> String {
    // 批量操作部分失败时，具体原因在 info 里
    if errno == 12
        && let Some(item) = value
            .get("info")
            .and_then(Value::as_array)
            .and_then(|list| list.iter().find(|item| errno_of(item) != 0))
    {
        let inner = errno_message(errno_of(item), item);
        return match item.get("path").and_then(Value::as_str) {
            Some(path) => format!("{path}：{inner}"),
            None => inner,
        };
    }
    let known = match errno {
        -6 => "登录已失效",
        -7 => "文件名不合法或没有权限",
        -8 => "已存在同名文件或文件夹",
        -9 | 31066 => "文件不存在",
        -10 => "网盘空间已满",
        2 => "请求参数错误",
        12 => "部分文件操作失败",
        111 => "有其他操作正在进行，请稍后重试",
        115 => "该文件禁止分享",
        132 => "触发安全验证：请完成弹出的短信验证后重试",
        31034 => "操作触发风控，请稍后在网页版操作或重新登录",
        31363 => "分块不存在，请重新上传",
        _ => "",
    };
    let server = ["show_msg", "errmsg", "error_msg"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str).filter(|s| !s.is_empty()));
    // 接口自己说明的原因比错误码表更准，优先用
    let message = match server {
        Some(m) => m,
        None if known.is_empty() => "百度网盘接口返回错误",
        None => known,
    };
    format!("{message}（errno {errno}）")
}

/// 给接口错误标上是哪一步出的错，方便排查
fn step(label: &str, e: AppError) -> AppError {
    match e {
        AppError::Api(m) => AppError::Api(format!("{label}失败：{m}")),
        other => other,
    }
}

/// 接口返回错误时把原始响应打到终端（响应里没有 Cookie），只取开头一段
fn log_failure(api: &str, value: &Value) {
    let text = value.to_string();
    let preview: String = text.chars().take(600).collect();
    eprintln!("[allpan] 百度网盘 {api} 返回错误：{preview}");
}

fn task_id(value: &Value) -> Option<String> {
    match value.get("taskid").or_else(|| value.get("task_id"))? {
        Value::Number(n) => n.as_u64().filter(|&id| id != 0).map(|id| id.to_string()),
        Value::String(s) => Some(s.clone()).filter(|s| !s.is_empty() && s != "0"),
        _ => None,
    }
}

/// 把 Cookie 头拆成键值对（安全验证流程要按账号带去 passport）
fn cookie_pairs(cookie: &str) -> BTreeMap<String, String> {
    cookie
        .split(';')
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// 把验证流程的会话 Cookie 并回 Cookie 头：新名字追加；已有名字只覆盖 BDCLND；
/// 返回合并结果与发生变化的名单（日志用）
fn merge_cookie_line(base: &str, extra: &BTreeMap<String, String>) -> (String, Vec<String>) {
    let mut pairs: Vec<(String, String)> = cookie_pairs(base).into_iter().collect();
    let mut changed = Vec::new();
    for (name, value) in extra {
        let existing = pairs.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name));
        match existing {
            Some(slot) => {
                if slot.0.eq_ignore_ascii_case("BDCLND") && slot.1 != *value {
                    changed.push(format!("{name}（覆盖）"));
                    slot.1 = value.clone();
                }
            }
            None => {
                changed.push(name.clone());
                pairs.push((name.clone(), value.clone()));
            }
        }
    }
    let line = pairs.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ");
    (line, changed)
}

/// 优先用完整 Cookie：网页端接口除了 BDUSS、STOKEN 还会校验 BAIDUID 等字段。
/// 只填了 BDUSS / STOKEN 的旧凭据仍然按两者拼接。
fn build_cookie(credentials: &Credentials) -> Result<String> {
    let Some(raw) = credentials.get("cookie").map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        let bduss = cookie_value(credentials, "bduss", "BDUSS")?;
        let stoken = cookie_value(credentials, "stoken", "STOKEN")?;
        return Ok(format!("BDUSS={bduss}; STOKEN={stoken}"));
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
    if !cookie.split(';').any(|pair| pair.trim().starts_with("BDUSS=")) {
        return Err(AppError::Invalid(
            "Cookie 里没有 BDUSS：请删除该网盘后重新「从浏览器导入」（导入会强制校验 BDUSS）。\
             若这是安全验证换血导致的，重新导入即可恢复"
                .into(),
        ));
    }
    Ok(cookie.to_owned())
}

/// 允许直接粘贴 "BDUSS=xxx"；值里不能有分号和空白，否则会拼坏 Cookie
fn cookie_value(credentials: &Credentials, key: &str, label: &str) -> Result<String> {
    let raw = credentials.get(key).map_or("", |s| s.trim());
    let value = raw.strip_prefix(label).and_then(|rest| rest.strip_prefix('=')).unwrap_or(raw).trim();
    if value.is_empty() {
        return Err(AppError::Invalid(format!("请填写 {label}")));
    }
    if value.contains(|c: char| c == ';' || c.is_whitespace() || c.is_control()) {
        return Err(AppError::Invalid(format!("{label} 格式不正确，只需填写 Cookie 的值")));
    }
    Ok(value.to_owned())
}

fn dir_path(fid: &str) -> Result<&str> {
    if fid.starts_with('/') {
        Ok(fid)
    } else {
        Err(AppError::Invalid(format!("无效的文件标识：{fid}")))
    }
}

/// 要修改的文件本身，根目录不能重命名、删除或移动
fn file_path(fid: &str) -> Result<&str> {
    match dir_path(fid)? {
        "/" => Err(AppError::Invalid("不能修改网盘根目录".into())),
        path => Ok(path),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// PCS 接口按路径下载，地址由固定的域名拼出来，不需要另外校验
fn pcs_download_url(path: &str, app_id: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(&format!("{PCS}/rest/2.0/pcs/file"))
        .map_err(|e| AppError::Internal(format!("下载地址拼接失败：{e}")))?;
    url.query_pairs_mut().append_pair("method", "download").append_pair("app_id", app_id).append_pair("path", path);
    Ok(url.into())
}

fn download_headers(ua: &str, cookie: &str) -> Vec<(&'static str, String)> {
    vec![("User-Agent", ua.to_owned()), ("Cookie", cookie.to_owned())]
}

fn block_size_for(size: u64) -> u64 {
    BLOCK_SIZE.max(size.div_ceil(MAX_BLOCKS).div_ceil(MB) * MB)
}

fn block_len(size: u64, block_size: u64, n: u32) -> u64 {
    size.saturating_sub(u64::from(n) * block_size).min(block_size)
}

fn modified_secs(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

struct LocalFile<'a> {
    path: &'a Path,
    size: u64,
    mtime: Option<u64>,
}

struct Hashes {
    content_md5: String,
    slice_md5: String,
    blocks: Vec<String>,
}

/// 读一遍文件，同时算出整个文件、开头 256 KB 和每个分块的 MD5
async fn hash_file(local: &LocalFile<'_>, block_size: u64, ctx: &UploadCtx) -> Result<Hashes> {
    let mut file = fs::File::open(local.path).await?;
    let (mut whole, mut slice, mut block) = (Md5::new(), Md5::new(), Md5::new());
    let mut block_fill = 0u64;
    let mut blocks = Vec::new();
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
        let mut chunk = &buf[..n];
        whole.update(chunk);
        if read_total < SLICE_LEN {
            let take = (SLICE_LEN - read_total).min(n as u64) as usize;
            slice.update(&chunk[..take]);
        }
        read_total += n as u64;
        while !chunk.is_empty() {
            let take = ((block_size - block_fill) as usize).min(chunk.len());
            block.update(&chunk[..take]);
            block_fill += take as u64;
            chunk = &chunk[take..];
            if block_fill == block_size {
                blocks.push(hex::encode(block.finalize_reset()));
                block_fill = 0;
            }
        }
        if read_total - reported >= HASH_REPORT {
            (ctx.progress)(UploadProgress::Hashing(read_total));
            reported = read_total;
        }
    }
    if read_total != local.size {
        return Err(AppError::Invalid("文件在上传期间被修改，请重试".into()));
    }
    // 空文件也要有一块
    if block_fill > 0 || blocks.is_empty() {
        blocks.push(hex::encode(block.finalize()));
    }
    Ok(Hashes { content_md5: hex::encode(whole.finalize()), slice_md5: hex::encode(slice.finalize()), blocks })
}

/// 续传信息，随传输队列保存；目标路径、本地文件大小或修改时间变了就作废
#[derive(Serialize, Deserialize)]
struct UploadSession {
    path: String,
    uploadid: String,
    block_size: u64,
    size: u64,
    mtime: Option<u64>,
    blocks: Vec<String>,
    /// 已上传的分块序号（从 0 开始）
    done: Vec<u32>,
}

impl UploadSession {
    fn matches(&self, path: &str, local: &LocalFile<'_>) -> bool {
        self.path == path
            && self.size == local.size
            && self.mtime == local.mtime
            && self.blocks.len() as u64 == local.size.div_ceil(self.block_size).max(1)
    }
}

/// 分享访问凭据，前端原样传回；randsk 是验证提取码后拿到的原始值（URL 编码形式）
#[derive(Serialize, Deserialize)]
struct ShareSession {
    surl: String,
    randsk: String,
    share_id: String,
    uk: String,
}

#[derive(Default)]
struct ShareMeta {
    title: String,
    share_id: String,
    uk: String,
}

/// 分享列表的字段有时是数字有时是字符串，统一按 Value 处理
fn share_entry(item: &Value) -> Option<DriveFile> {
    let fs_id = id_of(item.get("fs_id"));
    let path = item.get("path").and_then(Value::as_str)?;
    if fs_id.is_empty() {
        return None;
    }
    let is_dir = num_of(item.get("isdir")) == Some(1);
    let name = item
        .get("server_filename")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .map_or_else(|| basename(path).to_owned(), str::to_owned);
    Some(DriveFile {
        // 列目录要路径，转存要 fs_id，两个都放进 fid
        fid: format!("{fs_id}:{path}"),
        name,
        is_dir,
        size: if is_dir { None } else { num_of(item.get("size")) },
        time: num_of(item.get("server_mtime")).and_then(|t| i64::try_from(t).ok()).and_then(format_unix),
    })
}

fn num_of(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn id_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

#[derive(Default, Deserialize)]
struct TemplateVars {
    #[serde(default)]
    result: TemplateResult,
}

#[derive(Default, Deserialize)]
struct TemplateResult {
    bdstoken: Option<String>,
    /// 安全验证（authwidget）的一次性令牌，fields=["token"] 时返回
    token: Option<String>,
}

#[derive(Deserialize)]
struct QuotaInfo {
    #[serde(default)]
    total: u64,
    #[serde(default)]
    used: u64,
}

#[derive(Deserialize)]
struct ListPage {
    #[serde(default)]
    list: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    server_filename: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    isdir: i64,
    server_mtime: Option<i64>,
}

impl Entry {
    fn into_file(self) -> DriveFile {
        let is_dir = self.isdir == 1;
        DriveFile {
            fid: self.path,
            name: self.server_filename,
            is_dir,
            size: (!is_dir).then_some(self.size),
            time: self.server_mtime.and_then(format_unix),
        }
    }
}

#[derive(Deserialize)]
struct TrashPage {
    #[serde(default)]
    list: Vec<TrashEntry>,
}

#[derive(Deserialize)]
struct TrashEntry {
    fs_id: u64,
    server_filename: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    isdir: i64,
    server_mtime: Option<i64>,
}

impl TrashEntry {
    fn into_file(self) -> DriveFile {
        let is_dir = self.isdir == 1;
        DriveFile {
            fid: self.fs_id.to_string(),
            name: self.server_filename,
            is_dir,
            size: (!is_dir).then_some(self.size),
            time: self.server_mtime.and_then(format_unix),
        }
    }
}

#[derive(Deserialize)]
struct Metas {
    #[serde(default)]
    info: Vec<Meta>,
    #[serde(default)]
    list: Vec<Meta>,
}

#[derive(Deserialize)]
struct Meta {
    fs_id: u64,
    #[serde(default)]
    isdir: i64,
    size: Option<u64>,
    dlink: Option<String>,
}

#[derive(Deserialize)]
struct Precreate {
    #[serde(default)]
    return_type: i64,
    uploadid: Option<String>,
    #[serde(default)]
    block_list: Vec<u32>,
}

#[derive(Deserialize)]
struct ShareSet {
    link: Option<String>,
    shorturl: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证会话 Cookie 并轨：已有名字不覆盖（保住网盘会话），BDCLND 覆盖，新名字追加
    #[test]
    fn merge_keeps_session_and_appends_new() {
        let extra = BTreeMap::from([
            ("STOKEN".to_owned(), "passport-side".to_owned()),
            ("FPVERIFY".to_owned(), "abc".to_owned()),
            ("BDCLND".to_owned(), "new".to_owned()),
        ]);
        let (line, changed) = merge_cookie_line("BDUSS=x; STOKEN=pan-side; BDCLND=old", &extra);
        assert!(line.contains("BDUSS=x"));
        assert!(line.contains("STOKEN=pan-side"), "已有名字不覆盖");
        assert!(line.contains("BDCLND=new"), "BDCLND 覆盖");
        assert!(line.contains("FPVERIFY=abc"), "新名字追加");
        assert_eq!(changed.len(), 2);
    }

    #[test]
    fn paths() {
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/a", "b"), "/a/b");
        assert_eq!(basename("/a/b.txt"), "b.txt");
        assert!(file_path("/").is_err());
        assert_eq!(file_path("/a").unwrap(), "/a");
        assert!(dir_path("a").is_err());
    }

    #[test]
    fn errors() {
        let batch = json!({ "errno": 12, "info": [{ "errno": 0, "path": "/a" }, { "errno": -8, "path": "/b" }] });
        assert_eq!(errno_error(12, &batch).to_string(), "网盘接口返回错误：/b：已存在同名文件或文件夹（errno -8）");
        assert!(matches!(errno_error(-6, &json!({})), AppError::Auth(_)));
        assert_eq!(errno_message(999, &json!({ "show_msg": "服务繁忙" })), "服务繁忙（errno 999）");
        assert_eq!(errno_message(2, &json!({ "errno": 2, "show_msg": "文件已存在" })), "文件已存在（errno 2）");
        assert_eq!(errno_message(31024, &json!({ "error_msg": "no permission" })), "no permission（errno 31024）");
        assert_eq!(errno_of(&json!({ "errno": "-9" })), -9);
        assert_eq!(errno_of(&json!({ "error_code": 31363 })), 31363);
        assert_eq!(errno_of(&json!({ "list": [] })), 0);
        assert_eq!(task_id(&json!({ "taskid": 123 })).as_deref(), Some("123"));
        assert_eq!(task_id(&json!({ "taskid": 0 })), None);
    }

    #[test]
    fn cookie_values() {
        let creds = Credentials::from([
            ("bduss".to_owned(), " BDUSS=abc ".to_owned()),
            ("stoken".to_owned(), "a b".to_owned()),
        ]);
        assert_eq!(cookie_value(&creds, "bduss", "BDUSS").unwrap(), "abc");
        assert!(cookie_value(&creds, "stoken", "STOKEN").is_err());
        assert!(cookie_value(&creds, "missing", "X").is_err());
    }

    #[test]
    fn full_cookie() {
        let cookie = |v: &str| build_cookie(&Credentials::from([("cookie".to_owned(), v.to_owned())]));
        assert_eq!(cookie(" Cookie: BAIDUID=x; BDUSS=abc; STOKEN=s ").unwrap(), "BAIDUID=x; BDUSS=abc; STOKEN=s");
        assert_eq!(cookie("BDUSS=abc").unwrap(), "BDUSS=abc");
        // 只有 BDUSS_BFESS 不算
        assert!(cookie("BDUSS_BFESS=abc; STOKEN=s").is_err());
        assert!(cookie("BDUSS=abc;\nSTOKEN=s").is_err());
        // 没填完整 Cookie 时退回 BDUSS + STOKEN
        let legacy = Credentials::from([
            ("bduss".to_owned(), "abc".to_owned()),
            ("stoken".to_owned(), "def".to_owned()),
        ]);
        assert_eq!(build_cookie(&legacy).unwrap(), "BDUSS=abc; STOKEN=def");
    }

    #[test]
    fn share_entries() {
        let dir = share_entry(&json!({ "fs_id": 123, "path": "/a/b", "server_filename": "b", "isdir": "1", "size": "0" }))
            .unwrap();
        assert_eq!((dir.fid.as_str(), dir.is_dir, dir.size), ("123:/a/b", true, None));
        let file = share_entry(&json!({ "fs_id": "456", "path": "/a/c.txt", "isdir": 0, "size": "10" })).unwrap();
        assert_eq!((file.name.as_str(), file.is_dir, file.size), ("c.txt", false, Some(10)));
        assert!(share_entry(&json!({ "path": "/x" })).is_none());
        assert_eq!(task_id(&json!({ "task_id": 9 })).as_deref(), Some("9"));
    }

    #[test]
    fn pcs_url() {
        let url = pcs_download_url("/软件/a b.exe", "250528").unwrap();
        assert!(url.starts_with("https://d.pcs.baidu.com/rest/2.0/pcs/file?method=download&app_id=250528&path="));
        assert!(url.ends_with("path=%2F%E8%BD%AF%E4%BB%B6%2Fa+b.exe"));
        assert!(public_url(&url).is_ok());
    }

    #[test]
    fn block_layout() {
        assert_eq!(block_size_for(0), BLOCK_SIZE);
        assert_eq!(block_size_for(4 * 1024 * MB), BLOCK_SIZE);
        // 超过 1024 × 4 MB 时放大分块
        let big = 10 * 1024 * MB;
        assert!(block_size_for(big) > BLOCK_SIZE && big.div_ceil(block_size_for(big)) <= MAX_BLOCKS);
        assert_eq!(block_len(10 * MB, BLOCK_SIZE, 0), BLOCK_SIZE);
        assert_eq!(block_len(10 * MB, BLOCK_SIZE, 2), 2 * MB);
        assert_eq!(block_len(0, BLOCK_SIZE, 0), 0);
    }
}
