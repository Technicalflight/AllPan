//! 经典版蓝奏云的个人网盘（pc.woozooo.com），凭据是账号和密码。
//!
//! 登录走 accounts.woozooo.com，拿到 ylogin / phpdisk_info 等 Cookie；文件管理都是
//! doupload.php 的表单接口，按 task 编号区分操作，URL 上要带从网盘页面里抠出来的 uid 和 vei
//! （vei 和 PHPSESSID 绑定，换了会话要重新抠）。
//! 没有直链接口：下载时先取文件的分享链接，再走 lanzou_classic 的匿名分享解析。
//! 回收站只有网页（mydisk.php?item=recycle），列表从表格里读，操作是带 formhash 的表单。
//! 接口不能移动文件夹，只能在目标位置重建后把文件逐个移过去。
//! fid 编码成 "f{文件 ID}" / "d{文件夹 ID}"，根目录是 "-1"。

use std::collections::HashSet;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{NaiveDate, NaiveDateTime};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::header;
use reqwest::{Client, RequestBuilder, Response, Url};
use serde_json::Value;
use tokio_util::codec::{BytesCodec, FramedRead};

use super::lanzou_classic::{self, Classic, challenge_cookie, is_trusted, parse_size, unescape_html, zt};
use super::{
    DownloadLink, Drive, DriveFile, Quota, ShareLink, ShareOptions, TIME_FORMAT, UploadCtx, UploadProgress,
    ensure_folder_by_list, now_time,
};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;
use crate::share_link::LANZOU_CLASSIC;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                  Chrome/131.0.0.0 Safari/537.36";
const PC: &str = "https://pc.woozooo.com";
const MYDISK: &str = "https://pc.woozooo.com/mydisk.php";
const FILES_PAGE: &str = "https://pc.woozooo.com/mydisk.php?item=files&action=index";
const DOUPLOAD: &str = "https://pc.woozooo.com/doupload.php";
const HTML5UP: &str = "https://pc.woozooo.com/html5up.php";
const RECYCLE: &str = "https://pc.woozooo.com/mydisk.php?item=recycle&action=files";
const RECYCLE_POST: &str = "https://pc.woozooo.com/mydisk.php?item=recycle";
/// 回收站刚操作完，列表要过一会儿才刷新
const RECYCLE_DELAY: Duration = Duration::from_millis(1500);
/// 移动文件夹时最多重建这么多个（含子文件夹）
const MAX_FOLDERS: usize = 200;
const ACCOUNTS: &str = "https://accounts.woozooo.com";
const LOGIN: &str = "https://accounts.woozooo.com/accounts.php";
const LOGIN_REFERER: &str = "https://accounts.woozooo.com/accounts.php?action=login&ref=pc.woozooo.com";
/// 分享信息里没给域名时用这个
const SHARE_FALLBACK: &str = "https://pan.lanzoui.com";
const ROOT: &str = "-1";
const MAX_HOPS: usize = 8;
const MAX_PAGES: u32 = 1000;
/// 连续翻页太快会被限流（zt=4）
const PAGE_DELAY: Duration = Duration::from_millis(250);
const RETRY_DELAY: Duration = Duration::from_millis(600);
/// 上传不设总超时，其余请求都用这个
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

/// 网盘页脚本里形如 url:'/doupload.php?uid=4133097', data:{ 'vei':'B1UHVFBWVQgFB1JWAFo=' }
static UID: LazyLock<Regex> = LazyLock::new(|| re(r#"uid['"]?\s*[=:]\s*['"]?(\d{1,20})"#));
static VEI: LazyLock<Regex> = LazyLock::new(|| re(r#"vei['"]?\s*[=:]\s*['"]?([A-Za-z0-9_\-+/=]{1,256})"#));
static TAG: LazyLock<Regex> = LazyLock::new(|| re(r"<[^>]*>"));
static COMMENT: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<!--.*?-->"));
static SCRIPT: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<script\b.*?</script>"));
static INPUT: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<input\b[^>]*>"));
static VALUE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)\bvalue\s*=\s*["']?([^"'\s>]+)"#));
static CELL: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<td\b[^>]*>(.*?)</td>"));
static LINK: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<a\b[^>]*>(.*?)</a>"));

/// woozooo.com 各子域共用的 Cookie，加上 doupload 要带的 uid、vei
#[derive(Default, Clone)]
struct Session {
    cookies: Vec<(String, String)>,
    uid: String,
    vei: String,
}

impl Session {
    fn set(&mut self, name: &str, value: &str) {
        self.cookies.retain(|(n, _)| n != name);
        self.cookies.push((name.to_owned(), value.to_owned()));
    }

    fn has(&self, name: &str) -> bool {
        self.cookies.iter().any(|(n, v)| n == name && !v.is_empty() && v != "deleted")
    }

    fn header(&self) -> String {
        self.cookies.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ")
    }

    fn remember(&mut self, response: &Response) {
        for value in response.headers().get_all(header::SET_COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            let pair = text.split(';').next().unwrap_or_default();
            if let Some((name, value)) = pair.split_once('=') {
                let name = name.trim();
                if !name.is_empty() {
                    self.set(name, value.trim());
                }
            }
        }
    }
}

enum Target {
    Folder(String),
    File(String),
}

/// 移动文件夹时读出来的一层：原 ID、名字、父节点在树里的下标、直接包含的文件
struct Branch {
    id: String,
    name: String,
    parent: Option<usize>,
    files: Vec<String>,
}

pub struct LanzouPc {
    /// 不跟随跳转：登录要在跳转途中收集 Cookie，而且只允许在蓝奏云自己的域名之间跳
    http: Client,
    account: String,
    password: String,
    session: Mutex<Session>,
    classic: Classic,
}

impl LanzouPc {
    pub async fn login(credentials: &Credentials) -> Result<Self> {
        // 浏览器导入的 Cookie 会话：不用账号密码，直接种 ylogin / phpdisk_info
        let imported_cookie = credentials.get("cookie").map(|s| s.trim()).filter(|s| !s.is_empty());
        let account = credentials.get("account").map(|s| s.trim()).filter(|s| !s.is_empty());
        let password = credentials.get("password").map(|s| s.as_str()).filter(|s| !s.is_empty());
        if imported_cookie.is_none() {
            let (Some(_), Some(password)) = (account, password) else {
                return Err(AppError::Invalid("请填写蓝奏云经典版的账号和密码".into()));
            };
            if password.contains(|c: char| c.is_control()) {
                return Err(AppError::Invalid("密码不能包含控制字符".into()));
            }
        }
        // 不管请求头怎么写，蓝奏云都可能回压缩过的正文；明确只要 gzip / deflate，免得回 br（解不了）
        let mut headers = header::HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, header::HeaderValue::from_static("gzip, deflate"));
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .default_headers(headers)
            .build()?;
        let drive = Self {
            http,
            account: account.unwrap_or_default().to_owned(),
            password: password.unwrap_or_default().to_owned(),
            session: Mutex::default(),
            classic: Classic::new()?,
        };
        match imported_cookie {
            Some(cookie) => drive.sign_in_with_cookie(cookie).await?,
            None => drive.sign_in().await?,
        }
        Ok(drive)
    }

    /// 浏览器导入的 Cookie 会话：种入 ylogin / phpdisk_info 后打开网盘页抠 uid、vei
    async fn sign_in_with_cookie(&self, cookie: &str) -> Result<()> {
        let mut jar = Session::default();
        for pair in cookie.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=')
                && matches!(name.trim(), "ylogin" | "phpdisk_info" | "ylogins" | "uag" | "PHPSESSID")
            {
                jar.set(name.trim(), value.trim());
            }
        }
        if !jar.has("ylogin") || !jar.has("phpdisk_info") {
            return Err(AppError::Invalid(
                "Cookie 里没有蓝奏云登录凭据（ylogin / phpdisk_info），请在浏览器登录后再导入".into(),
            ));
        }
        // 第一次打开网盘页建立 PHPSESSID，第二次抠出和这个会话绑定的 uid、vei
        let page = Url::parse(FILES_PAGE).expect("valid url");
        self.fetch(&mut jar, page.clone(), MYDISK).await?;
        let html = self.fetch(&mut jar, page, MYDISK).await?;
        let Some((uid, vei)) = scrape_tokens(&html) else {
            log_raw("网盘页", &html);
            return Err(AppError::Auth(
                "蓝奏云 Cookie 有效但没能打开网盘页面，可能已过期，请重新登录后再次导入".into(),
            ));
        };
        jar.uid = uid;
        jar.vei = vei;
        *self.session.lock().expect("session lock") = jar;
        Ok(())
    }

    /// 账号密码登录，成功后换掉整个会话；会话过期时也用它重新登录
    async fn sign_in(&self) -> Result<()> {
        // Cookie 会话（浏览器导入）没有账号密码，过期了只能重新导入
        if self.account.is_empty() || self.password.is_empty() {
            return Err(AppError::Auth(
                "蓝奏云登录会话已过期：请重新从浏览器导入，或删除后用账号密码登录".into(),
            ));
        }
        let mut jar = Session::default();
        let form = [
            ("task", "uselogin"),
            ("username", self.account.as_str()),
            ("password", self.password.as_str()),
            ("ref", "pc.woozooo.com"),
        ];
        let mut body = String::new();
        // 登录页可能先回人机校验页，算好 Cookie 重放
        for _ in 0..4 {
            let mut request = self
                .http
                .post(LOGIN)
                .timeout(REQUEST_TIMEOUT)
                .header(header::USER_AGENT, UA)
                .header(header::ORIGIN, ACCOUNTS)
                .header(header::REFERER, LOGIN_REFERER)
                .header("X-Requested-With", "XMLHttpRequest")
                .header(header::ACCEPT, "application/json, text/javascript, */*; q=0.01");
            if !jar.cookies.is_empty() {
                request = request.header(header::COOKIE, jar.header());
            }
            let response = request.form(&form).send().await?;
            jar.remember(&response);
            body = read_text(response).await?;
            if body.contains("\"zt\"") {
                break;
            }
            let Some(cookie) = challenge_cookie(&body) else { break };
            jar.set("acw_sc__v2", &cookie);
        }
        let json: Value = serde_json::from_str(&body).map_err(|_| {
            log_raw("登录", &body);
            AppError::Api("蓝奏云登录页返回异常，可能要求人机验证，请稍后再试".into())
        })?;
        let msgs = json.get("msgs").and_then(Value::as_str).unwrap_or_default();
        if zt(&json) != 1 {
            log_raw("登录", &body);
            let message = clean(msgs);
            return Err(AppError::Auth(if message.is_empty() {
                "蓝奏云登录失败，请检查账号密码".into()
            } else {
                format!("蓝奏云：{message}")
            }));
        }
        // msgs 是登录中转地址，跟着它跳一圈才会在 pc.woozooo.com 种下登录 Cookie
        let relay = Url::parse(ACCOUNTS)
            .and_then(|base| base.join(msgs))
            .map_err(|_| AppError::Api("蓝奏云登录跳转地址无效".into()))?;
        self.fetch(&mut jar, relay, &format!("{ACCOUNTS}/")).await?;
        if !jar.has("ylogin") || !jar.has("phpdisk_info") {
            return Err(AppError::Auth("蓝奏云登录后没有拿到登录凭据，请稍后重试".into()));
        }
        // 第一次打开网盘页建立 PHPSESSID，第二次抠出和这个会话绑定的 uid、vei
        let page = Url::parse(FILES_PAGE).expect("valid url");
        self.fetch(&mut jar, page.clone(), MYDISK).await?;
        let html = self.fetch(&mut jar, page, MYDISK).await?;
        let Some((uid, vei)) = scrape_tokens(&html) else {
            log_raw("网盘页", &html);
            return Err(AppError::Auth("蓝奏云登录后没能打开网盘页面，请稍后重试".into()));
        };
        jar.uid = uid;
        jar.vei = vei;
        *self.session.lock().expect("session lock") = jar;
        Ok(())
    }

    /// GET 页面：只在蓝奏云自己的域名之间手动跟随跳转，遇到人机校验算好 Cookie 重放一次
    async fn fetch(&self, jar: &mut Session, mut url: Url, referer: &str) -> Result<String> {
        let mut challenged = false;
        for _ in 0..MAX_HOPS {
            if !is_trusted(&url) {
                return Err(AppError::Api("蓝奏云跳转到了陌生地址，已停止".into()));
            }
            let mut request =
                self.http.get(url.clone()).timeout(REQUEST_TIMEOUT).header(header::USER_AGENT, UA).header(header::REFERER, referer);
            if !jar.cookies.is_empty() {
                request = request.header(header::COOKIE, jar.header());
            }
            let response = request.send().await?;
            jar.remember(&response);
            let status = response.status();
            if status.is_redirection() {
                url = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|location| url.join(location).ok())
                    .ok_or_else(|| AppError::Api("蓝奏云跳转地址无效".into()))?;
                continue;
            }
            if matches!(status.as_u16(), 401 | 403) {
                return Err(expired());
            }
            let body = read_text(response).await?;
            if let Some(cookie) = challenge_cookie(&body)
                && !challenged
            {
                challenged = true;
                jar.set("acw_sc__v2", &cookie);
                continue;
            }
            if !status.is_success() {
                return Err(AppError::Api(format!("蓝奏云页面打开失败（HTTP {status}）")));
            }
            return Ok(body);
        }
        Err(AppError::Api("蓝奏云页面跳转次数过多".into()))
    }

    /// 带上 uid、vei 的接口地址，以及当前的 Cookie
    fn endpoint(&self, base: &str) -> Result<(Url, String)> {
        let session = self.session.lock().expect("session lock");
        let url = Url::parse_with_params(base, [("uid", session.uid.as_str()), ("vei", session.vei.as_str())])
            .map_err(|_| AppError::Internal("蓝奏云接口地址无效".into()))?;
        Ok((url, session.header()))
    }

    fn post(&self, url: Url, cookie: &str) -> RequestBuilder {
        self.http
            .post(url)
            .header(header::USER_AGENT, UA)
            .header(header::REFERER, MYDISK)
            .header(header::ORIGIN, PC)
            .header(header::COOKIE, cookie)
    }

    fn remember(&self, response: &Response) {
        self.session.lock().expect("session lock").remember(response);
    }

    /// doupload.php；会话过期时用保存的账号密码重新登录一次再试
    async fn call(&self, fields: &[(&str, String)], list: bool) -> Result<Value> {
        match self.call_once(fields, list).await {
            Err(AppError::Auth(_)) => {
                self.sign_in().await?;
                self.call_once(fields, list).await
            }
            other => other,
        }
    }

    /// zt=2 只在列表接口里表示"没有更多了"，其他接口算失败
    async fn call_once(&self, fields: &[(&str, String)], list: bool) -> Result<Value> {
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(RETRY_DELAY * attempt).await;
            }
            let (url, cookie) = self.endpoint(DOUPLOAD)?;
            let response = self
                .post(url, &cookie)
                .timeout(REQUEST_TIMEOUT)
                .header("X-Requested-With", "XMLHttpRequest")
                .form(fields)
                .send()
                .await?;
            self.remember(&response);
            let status = response.status();
            if matches!(status.as_u16(), 401 | 403) {
                return Err(expired());
            }
            if status.as_u16() == 429 {
                continue;
            }
            let body = read_text(response).await?;
            let Ok(json) = serde_json::from_str::<Value>(&body) else {
                if let Some(cookie) = challenge_cookie(&body) {
                    self.session.lock().expect("session lock").set("acw_sc__v2", &cookie);
                    continue;
                }
                log_raw("接口", &body);
                return Err(AppError::Api("蓝奏云返回了验证页面，请到网页版过一下验证后重试".into()));
            };
            match zt(&json) {
                1 => return Ok(json),
                2 if list => return Ok(json),
                4 => continue,
                9 => return Err(expired()),
                _ => {
                    log_raw("接口", &body);
                    return Err(api_error(&json));
                }
            }
        }
        Err(too_frequent())
    }

    /// 文件（task 22）或文件夹（task 18）的分享地址和提取码
    async fn share_info(&self, target: &Target) -> Result<(Url, Option<String>)> {
        let (url, pwd, enabled) = self.share_details(target).await?;
        Ok((url, pwd.filter(|_| enabled)))
    }

    /// 分享地址、网盘给的提取码（不管开没开都有）和提取码开关
    async fn share_details(&self, target: &Target) -> Result<(Url, Option<String>, bool)> {
        let (task, id, key) = match target {
            Target::File(id) => ("22", id, "f_id"),
            // 参数名就叫 file_id，传的是文件夹 ID
            Target::Folder(id) => ("18", id, "new_url"),
        };
        let json = self.call(&[("task", task.into()), ("file_id", id.clone())], false).await?;
        let info = json.get("info").filter(|v| v.is_object()).ok_or_else(|| {
            log_raw("分享信息", &json.to_string());
            AppError::Api("蓝奏云没有返回分享信息".into())
        })?;
        let raw = info.get(key).and_then(Value::as_str).unwrap_or_default();
        let domain = info.get("is_newd").and_then(Value::as_str).unwrap_or_default();
        let url = share_url(raw, domain)?;
        // onof 是提取码开关；没有这个字段时按给了提取码就有算（下载时带错了会再不带重试）
        let onof = info.get("onof");
        let enabled = onof.is_none_or(|v| v.as_str() == Some("1") || v.as_i64() == Some(1));
        eprintln!(
            "[allpan] 蓝奏云经典版分享信息：onof={}，{}给了提取码",
            onof.map_or_else(|| "无".to_owned(), Value::to_string),
            if info.get("pwd").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) { "" } else { "没" },
        );
        let pwd = info
            .get("pwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok((url, pwd, enabled))
    }

    /// 按匿名分享打开自己的文件，解析出直链
    async fn open_and_download(&self, key: &str, pwd: Option<&str>) -> Result<DownloadLink> {
        let opened = self.classic.open(key, pwd).await?;
        let session = lanzou_classic::session(&opened.session)
            .ok_or_else(|| AppError::Internal("蓝奏云分享会话无效".into()))?;
        Ok(self.classic.download(&session, lanzou_classic::SELF_FILE).await?.link)
    }

    /// 提取码：文件 task 23、文件夹 task 16；shows=0 是关掉提取码（普通用户可能不允许）
    async fn set_code(&self, target: &Target, code: Option<&str>) -> Result<()> {
        let (task, key, id) = match target {
            Target::File(id) => ("23", "file_id", id),
            Target::Folder(id) => ("16", "folder_id", id),
        };
        let code = code.map(str::trim).filter(|s| !s.is_empty());
        let fields = [
            ("task", task.to_owned()),
            (key, id.clone()),
            ("shows", if code.is_some() { "1" } else { "0" }.to_owned()),
            ("shownames", code.unwrap_or_default().to_owned()),
        ];
        self.call(&fields, false).await.map(drop)
    }

    /// 文件夹名（task 18 的分享信息里带着）
    async fn folder_name(&self, id: &str) -> Result<String> {
        let json = self.call(&[("task", "18".into()), ("file_id", id.to_owned())], false).await?;
        let name = json.get("info").map(|info| clean(str_of(info, &["name"]))).unwrap_or_default();
        if name.is_empty() {
            log_raw("文件夹信息", &json.to_string());
            return Err(AppError::Api("蓝奏云没有返回文件夹名".into()));
        }
        Ok(name)
    }

    /// 接口不能移动文件夹：先把整棵树读出来，在目标位置按原样建文件夹、把文件逐个移过去，
    /// 确认原来的文件夹都空了再把它删进回收站。新文件夹的分享链接、提取码和描述都是新的
    async fn move_folder(&self, id: &str, target_folder: &str) -> Result<()> {
        let name = self.folder_name(id).await?;
        let mut tree = vec![Branch { id: id.to_owned(), name: name.clone(), parent: None, files: Vec::new() }];
        let mut i = 0;
        while i < tree.len() {
            if tree.len() > MAX_FOLDERS {
                return Err(AppError::Invalid(format!("「{name}」里的文件夹太多，蓝奏云经典版没法整个移动")));
            }
            let src = tree[i].id.clone();
            if src == target_folder {
                return Err(AppError::Invalid("不能把文件夹移动到它自己里面".into()));
            }
            for entry in self.list(&format!("d{src}")).await? {
                match target(&entry.fid)? {
                    Target::Folder(sub) => {
                        tree.push(Branch { id: sub, name: entry.name, parent: Some(i), files: Vec::new() });
                    }
                    Target::File(file) => tree[i].files.push(file),
                }
            }
            i += 1;
        }
        self.move_tree(&tree, target_folder).await.map_err(|e| {
            eprintln!("[allpan] 蓝奏云经典版移动文件夹失败：{e}");
            AppError::Api(format!(
                "移动「{name}」没有完成：{e}。已经移过去的文件在目标位置新建的「{name}」里，原文件夹没有删除"
            ))
        })
    }

    async fn move_tree(&self, tree: &[Branch], target_folder: &str) -> Result<()> {
        let mut created: Vec<String> = Vec::with_capacity(tree.len());
        for branch in tree {
            let parent = branch.parent.map_or_else(|| target_folder.to_owned(), |p| created[p].clone());
            let folder = folder_id(&self.create_folder(&format!("d{parent}"), &branch.name).await?.fid)?;
            for file in &branch.files {
                tokio::time::sleep(PAGE_DELAY).await;
                let fields = [("task", "20".into()), ("file_id", file.clone()), ("folder_id", folder.clone())];
                self.call(&fields, false).await?;
            }
            created.push(folder);
        }
        // 原文件夹里还有文件（比如移动途中有新上传）就不删
        for branch in tree {
            if self.list(&format!("d{}", branch.id)).await?.iter().any(|f| !f.is_dir) {
                return Err(AppError::Api(format!("「{}」里还有文件没移走", branch.name)));
            }
        }
        self.call(&[("task", "3".into()), ("folder_id", tree[0].id.clone())], false).await.map(drop)
    }

    /// 用当前会话打开网盘里的页面，途中种下的 Cookie 记回会话
    async fn page(&self, url: Url, referer: &str) -> Result<String> {
        let mut jar = self.session.lock().expect("session lock").clone();
        let html = self.fetch(&mut jar, url, referer).await?;
        let mut session = self.session.lock().expect("session lock");
        for (name, value) in &jar.cookies {
            session.set(name, value);
        }
        Ok(html)
    }

    /// 回收站页面（action=files 是列表，其他是对应操作的确认页）；登录失效时会被带到登录页
    /// （里面没有 recycle），重新登录再打开一次
    async fn recycle_page(&self, action: &str) -> Result<String> {
        let url = Url::parse_with_params(MYDISK, [("item", "recycle"), ("action", action)])
            .map_err(|_| AppError::Internal("蓝奏云回收站地址无效".into()))?;
        match self.page(url.clone(), MYDISK).await {
            Ok(html) if html.contains("recycle") => return Ok(html),
            Ok(_) | Err(AppError::Auth(_)) => self.sign_in().await?,
            Err(e) => return Err(e),
        }
        let html = self.page(url, MYDISK).await?;
        if html.contains("recycle") {
            return Ok(html);
        }
        log_raw("回收站页面", &html);
        Err(AppError::Api("蓝奏云回收站页面打开失败，请稍后重试".into()))
    }

    /// 回收站里按勾选的文件、文件夹批量操作
    async fn recycle_batch(&self, task: &str, fids: &[String], what: &str) -> Result<()> {
        if fids.is_empty() {
            return Ok(());
        }
        let mut fields = vec![("action", "files".to_owned()), ("task", task.to_owned())];
        fields.extend(selection(fids)?);
        self.recycle_op(fields, what, |left| !left.iter().any(|f| fids.contains(&f.fid))).await
    }

    /// 回收站的表单操作：从回收站页面拿 formhash 一起 POST 回去。批量操作会先回一个确认页
    /// （里面带 formhash），照着再提交一次。回执里有"成功"就算成，没有就等一会儿重新读回收站，
    /// 用 done 核对结果
    async fn recycle_op(
        &self,
        fields: Vec<(&str, String)>,
        what: &str,
        done: impl Fn(&[DriveFile]) -> bool,
    ) -> Result<()> {
        let action = fields.iter().find(|(k, _)| *k == "action").map_or("files", |(_, v)| v.as_str());
        let html = self.recycle_page(action).await?;
        let mut hash = formhash(&html).ok_or_else(|| {
            log_raw("回收站页面", &html);
            AppError::Api("蓝奏云回收站页面里没有表单校验码，请稍后重试".into())
        })?;
        let mut body = String::new();
        for _ in 0..2 {
            let mut form = fields.clone();
            form.push(("formhash", hash.clone()));
            body = self.recycle_post(&form).await?;
            if visible_text(&body).contains("成功") {
                return Ok(());
            }
            match formhash(&body) {
                Some(next) => hash = next,
                None => break,
            }
        }
        tokio::time::sleep(RECYCLE_DELAY).await;
        if done(&parse_trash(&self.recycle_page("files").await?)) {
            return Ok(());
        }
        log_raw(what, &body);
        Err(AppError::Api(format!("蓝奏云{what}没有成功，请到网页版的回收站看一下")))
    }

    /// POST 回收站表单，跳转的话跟过去，返回最后的页面
    async fn recycle_post(&self, form: &[(&str, String)]) -> Result<String> {
        let cookie = self.session.lock().expect("session lock").header();
        let response = self
            .http
            .post(RECYCLE_POST)
            .timeout(REQUEST_TIMEOUT)
            .header(header::USER_AGENT, UA)
            .header(header::REFERER, RECYCLE)
            .header(header::ORIGIN, PC)
            .header(header::COOKIE, cookie)
            .form(form)
            .send()
            .await?;
        self.remember(&response);
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(expired());
        }
        let next = if status.is_redirection() {
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|location| Url::parse(RECYCLE_POST).ok()?.join(location).ok())
        } else {
            None
        };
        // 回执只用来判断结果，读不到就靠调用方重新核对
        Ok(match next {
            Some(url) => self.page(url, RECYCLE).await.unwrap_or_default(),
            None => read_text(response).await.unwrap_or_default(),
        })
    }

    async fn upload_once(&self, folder: &str, name: &str, src: &Path, size: u64, ctx: &UploadCtx) -> Result<()> {
        let file = tokio::fs::File::open(src).await?;
        let progress = ctx.progress.clone();
        let mut sent = 0u64;
        let stream = FramedRead::new(file, BytesCodec::new()).map(move |chunk| {
            chunk.map(|bytes| {
                sent += bytes.len() as u64;
                progress(UploadProgress::Uploading(sent));
                bytes.freeze()
            })
        });
        let part = reqwest::multipart::Part::stream_with_length(reqwest::Body::wrap_stream(stream), size)
            .file_name(name.to_owned())
            .mime_str("application/octet-stream")
            .map_err(|e| AppError::Internal(format!("MIME 解析失败：{e}")))?;
        let form = reqwest::multipart::Form::new()
            .text("task", "1")
            .text("vie", "2")
            .text("ve", "2")
            .text("id", "WU_FILE_0")
            .text("name", name.to_owned())
            .text("folder_id_bb_n", folder.to_owned())
            .part("upload_file", part);
        let (url, cookie) = self.endpoint(HTML5UP)?;
        let response = tokio::select! {
            response = self.post(url, &cookie).multipart(form).send() => response?,
            () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
        };
        self.remember(&response);
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(expired());
        }
        let body = read_text(response).await?;
        if !status.is_success() {
            log_raw("上传", &body);
            return Err(AppError::Api(format!("蓝奏云上传失败（HTTP {status}）")));
        }
        let Ok(json) = serde_json::from_str::<Value>(&body) else {
            log_raw("上传", &body);
            return Err(AppError::Api("蓝奏云上传返回了验证页面，请到网页版过一下验证后重试".into()));
        };
        match zt(&json) {
            1 => Ok(()),
            4 => Err(too_frequent()),
            9 => Err(expired()),
            _ => {
                log_raw("上传", &body);
                Err(api_error(&json))
            }
        }
    }
}

#[async_trait]
impl Drive for LanzouPc {
    /// 经典版没有查询容量的接口
    async fn quota(&self) -> Result<Quota> {
        Ok(Quota::default())
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let folder = folder_id(fid)?;
        let mut files = Vec::new();
        // 子文件夹一次全部返回，不分页
        let json = self.call(&[("task", "47".into()), ("folder_id", folder.clone())], true).await?;
        for item in items(&json) {
            let Some(id) = id_of(item, "fol_id").or_else(|| id_of(item, "id")) else { continue };
            files.push(DriveFile {
                fid: format!("d{id}"),
                name: clean(str_of(item, &["name", "name_all"])),
                is_dir: true,
                size: None,
                time: item_time(item),
            });
        }
        let mut seen = HashSet::new();
        for pg in 1..=MAX_PAGES {
            if pg > 1 {
                tokio::time::sleep(PAGE_DELAY).await;
            }
            let fields = [("task", "5".into()), ("folder_id", folder.clone()), ("pg", pg.to_string())];
            let json = self.call(&fields, true).await?;
            let page = items(&json);
            if zt(&json) == 2 || page.is_empty() {
                return Ok(files);
            }
            let mut added = 0;
            for item in page {
                let Some(id) = id_of(item, "id") else { continue };
                if !seen.insert(id.clone()) {
                    continue;
                }
                added += 1;
                files.push(DriveFile {
                    fid: format!("f{id}"),
                    // name 可能被截断，name_all 才是完整文件名
                    name: clean(str_of(item, &["name_all", "name"])),
                    is_dir: false,
                    // 大小是 "1.2 M" 这种展示文字，只是近似值
                    size: item.get("size").and_then(Value::as_str).and_then(parse_size),
                    time: item_time(item),
                });
            }
            // 整页都是读过的：服务器在重复最后一页，已经读全了
            if added == 0 {
                return Ok(files);
            }
        }
        Err(super::too_many_pages(MAX_PAGES as usize))
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let parent = folder_id(parent_fid)?;
        let fields = [
            ("task", "2".into()),
            ("parent_id", parent),
            ("folder_name", name.to_owned()),
            ("folder_description", String::new()),
        ];
        let json = self.call(&fields, false).await?;
        let id = id_of(&json, "text")
            .filter(|id| id.chars().all(|c| c.is_ascii_digit()))
            .ok_or_else(|| AppError::Api("蓝奏云没有返回新文件夹的 ID".into()))?;
        Ok(DriveFile { fid: format!("d{id}"), name: name.to_owned(), is_dir: true, size: None, time: Some(now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let fields = match target(fid)? {
            Target::Folder(id) => vec![
                ("task", "4".into()),
                ("folder_id", id),
                ("folder_name", name.to_owned()),
                ("folder_description", String::new()),
            ],
            Target::File(id) => {
                vec![("task", "46".into()), ("file_id", id), ("file_name", name.to_owned()), ("type", "2".into())]
            }
        };
        self.call(&fields, false).await.map(drop)
    }

    async fn delete(&self, fids: &[String]) -> Result<()> {
        let targets = fids.iter().map(|fid| target(fid)).collect::<Result<Vec<_>>>()?;
        for target in targets {
            let fields = match target {
                Target::Folder(id) => [("task", "3".into()), ("folder_id", id)],
                Target::File(id) => [("task", "6".into()), ("file_id", id)],
            };
            self.call(&fields, false).await?;
        }
        Ok(())
    }

    /// 没有直链接口：取文件的分享链接，按匿名分享解析出直链
    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let Target::File(id) = target(fid)? else {
            return Err(AppError::Invalid("文件夹没有下载地址".into()));
        };
        let (url, pwd, enabled) = self.share_details(&Target::File(id)).await?;
        let key = share_key(&url)?;
        // 实测 onof="0" 时分享页照样要提取码（普通账号关不掉），所以开关只决定先试哪种：
        // 先按开关来，被拒（提取码不正确 / 需要提取码）再换另一种
        let (first, second) = if enabled { (pwd.as_deref(), None) } else { (None, pwd.as_deref()) };
        match self.open_and_download(&key, first).await {
            Err(AppError::Invalid(message)) if pwd.is_some() && message.contains("提取码") => {
                eprintln!(
                    "[allpan] 蓝奏云经典版{}提取码下载被拒（{message}），改为{}提取码重试",
                    if first.is_some() { "带" } else { "不带" },
                    if second.is_some() { "带" } else { "不带" },
                );
                self.open_and_download(&key, second).await
            }
            other => other,
        }
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        ensure_folder_by_list(self, parent_fid, name).await
    }

    /// 单次表单上传，没有秒传和分片；单文件大小、文件类型的限制由服务端判断
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let folder = folder_id(parent_fid)?;
        let size = tokio::fs::metadata(src).await?.len();
        if size == 0 {
            return Err(AppError::Invalid("不能上传空文件".into()));
        }
        match self.upload_once(&folder, name, src, size, &ctx).await {
            Err(AppError::Auth(_)) => {
                self.sign_in().await?;
                self.upload_once(&folder, name, src, size, &ctx).await
            }
            other => other,
        }
    }

    /// 链接永久有效；提取码按选的设置改。关掉提取码普通账号可能不允许，失败就沿用原来的
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        let [fid] = fids else {
            return Err(AppError::Invalid("蓝奏云经典版一次只能分享一个文件或文件夹".into()));
        };
        let target = target(fid)?;
        let mut warnings = Vec::new();
        if options.expire_days.is_some() {
            warnings.push("蓝奏云经典版的分享链接永久有效，选的有效期没有生效");
        }
        match self.set_code(&target, options.password.as_deref()).await {
            Ok(()) => {}
            Err(e) if options.password.is_some() => return Err(e),
            Err(e) => {
                eprintln!("[allpan] 蓝奏云经典版关闭提取码失败：{e}");
                warnings.push("蓝奏云没让关掉提取码，链接还是要提取码");
            }
        }
        let (url, password) = self.share_info(&target).await?;
        let warning = (!warnings.is_empty()).then(|| warnings.join("；"));
        Ok(ShareLink { url: url.to_string(), password, expires_at: None, warning })
    }

    /// 文件一个个移；文件夹接口不支持，在目标位置重建后把文件移过去（见 move_folder）
    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        let folder = folder_id(target_fid)?;
        let targets = fids.iter().map(|fid| target(fid)).collect::<Result<Vec<_>>>()?;
        for target in targets {
            match target {
                Target::File(id) => {
                    self.call(&[("task", "20".into()), ("file_id", id), ("folder_id", folder.clone())], false).await?;
                }
                Target::Folder(id) => self.move_folder(&id, &folder).await?,
            }
        }
        Ok(())
    }

    async fn copy_files(&self, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("蓝奏云经典版的复制"))
    }

    /// 回收站网页里的列表，过长的名字网页上就是截断的
    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Ok(parse_trash(&self.recycle_page("files").await?))
    }

    async fn restore(&self, fids: &[String]) -> Result<()> {
        self.recycle_batch("restore_recycle", fids, "恢复文件").await
    }

    async fn delete_forever(&self, fids: &[String]) -> Result<()> {
        self.recycle_batch("delete_complete_recycle", fids, "彻底删除").await
    }

    async fn empty_trash(&self) -> Result<()> {
        let fields = vec![("action", "delete_all".to_owned()), ("task", "delete_all".to_owned())];
        self.recycle_op(fields, "清空回收站", <[DriveFile]>::is_empty).await
    }
}

fn expired() -> AppError {
    AppError::Auth("蓝奏云经典版登录已失效，请重新登录".into())
}

fn too_frequent() -> AppError {
    AppError::Api("蓝奏云请求太频繁，请稍后再试".into())
}

fn invalid_fid() -> AppError {
    AppError::Invalid("蓝奏云文件标识无效".into())
}

/// 失败时把原始返回打到日志，方便对照原因
fn log_raw(what: &str, body: &str) {
    let raw: String = body.chars().take(800).collect();
    eprintln!("[allpan] 蓝奏云经典版{what}失败：{raw}");
}

/// 读响应正文。reqwest 没开自动解压，压缩过的正文在这里按 Content-Encoding（或 gzip 魔数）解开
pub(super) async fn read_text(response: Response) -> Result<String> {
    let encoding = response
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bytes = response.bytes().await?;
    let plain = decompress(&encoding, &bytes);
    match String::from_utf8(plain) {
        Ok(text) => Ok(text),
        Err(e) => {
            let head: String = e.as_bytes().iter().take(16).map(|b| format!("{b:02x}")).collect();
            eprintln!("[allpan] 蓝奏云经典版返回的正文不是文本：Content-Encoding={encoding:?}，开头 {head}");
            Ok(String::from_utf8_lossy(e.as_bytes()).into_owned())
        }
    }
}

/// 解不开就原样返回
pub(super) fn decompress(encoding: &str, bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let attempt = |reader: &mut dyn Read| {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).ok().filter(|_| !out.is_empty()).map(|_| out)
    };
    let decoded = if bytes.starts_with(&[0x1f, 0x8b]) || encoding.contains("gzip") {
        attempt(&mut flate2::read::MultiGzDecoder::new(bytes))
    } else if encoding.contains("deflate") {
        // deflate 按标准是 zlib 包着的，也有服务器直接回裸 deflate
        attempt(&mut flate2::read::ZlibDecoder::new(bytes)).or_else(|| attempt(&mut flate2::read::DeflateDecoder::new(bytes)))
    } else {
        None
    };
    decoded.unwrap_or_else(|| bytes.to_vec())
}

/// info / text 里的错误文案，可能带 HTML 标签
fn api_error(json: &Value) -> AppError {
    let text = ["info", "text"]
        .iter()
        .find_map(|k| json.get(*k).and_then(Value::as_str))
        .map(clean)
        .filter(|s| !s.is_empty());
    AppError::Api(text.map_or_else(|| "蓝奏云操作失败".into(), |t| format!("蓝奏云：{t}")))
}

fn clean(text: &str) -> String {
    unescape_html(&TAG.replace_all(text, "")).trim().to_owned()
}

fn scrape_tokens(html: &str) -> Option<(String, String)> {
    let uid = UID.captures(html)?.get(1)?.as_str().to_owned();
    let vei = VEI.captures(html)?.get(1)?.as_str().to_owned();
    Some((uid, vei))
}

/// 网页上能看到的文字（去掉脚本、注释和标签）
fn visible_text(html: &str) -> String {
    let html = SCRIPT.replace_all(html, "");
    clean(&COMMENT.replace_all(&html, ""))
}

fn input_value(input: &str) -> Option<String> {
    VALUE.captures(input).map(|c| c[1].to_owned()).filter(|v| !v.is_empty())
}

fn formhash(html: &str) -> Option<String> {
    INPUT.find_iter(html).map(|m| m.as_str()).find(|i| i.contains("formhash")).and_then(input_value)
}

/// 回收站表单里勾选的文件（fl_sel_ids）和文件夹（fd_sel_ids）
fn selection(fids: &[String]) -> Result<Vec<(&'static str, String)>> {
    fids.iter()
        .map(|fid| {
            Ok(match target(fid)? {
                Target::File(id) => ("fl_sel_ids[]", id),
                Target::Folder(id) => ("fd_sel_ids[]", id),
            })
        })
        .collect()
}

/// 回收站表格：每行一个勾选框（fl_sel_ids / fd_sel_ids 带 ID），名字在链接里，
/// 后面几格是大小和删除日期
fn parse_trash(html: &str) -> Vec<DriveFile> {
    let html = COMMENT.replace_all(html, "");
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for row in html.split("<tr").skip(1) {
        let row = row.split("</tr>").next().unwrap_or_default();
        let Some((is_dir, id)) = INPUT.find_iter(row).map(|m| m.as_str()).find_map(|input| {
            let is_dir = if input.contains("fl_sel_ids") {
                false
            } else if input.contains("fd_sel_ids") {
                true
            } else {
                return None;
            };
            input_value(input).filter(|v| v.chars().all(|c| c.is_ascii_digit())).map(|id| (is_dir, id))
        }) else {
            continue;
        };
        let fid = format!("{}{id}", if is_dir { 'd' } else { 'f' });
        if !seen.insert(fid.clone()) {
            continue;
        }
        let name = LINK
            .captures_iter(row)
            .map(|c| clean(&c[1].replace("&nbsp;", " ")))
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let cells: Vec<String> = CELL.captures_iter(row).map(|c| clean(&c[1].replace("&nbsp;", " "))).collect();
        let time = cells.iter().find_map(|c| item_time(&serde_json::json!({ "time": c })));
        let size = if is_dir { None } else { cells.iter().skip(1).find_map(|c| parse_size(c)) };
        files.push(DriveFile { fid, name, is_dir, size, time });
    }
    files
}

fn items(json: &Value) -> &[Value] {
    json.get("text").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// ID 字段可能是数字也可能是字符串
fn id_of(item: &Value, key: &str) -> Option<String> {
    let id = match item.get(key)? {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!id.is_empty() && id != "0").then_some(id)
}

fn str_of<'a>(item: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().find_map(|k| item.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or_default()
}

/// 时间可能是日期，也可能是"3 天前"这类文字；后者和前端约定的格式不一致，不显示
fn item_time(item: &Value) -> Option<String> {
    let text = item.get("time").and_then(Value::as_str)?.trim();
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M"))
        .map(|t| t.format(TIME_FORMAT).to_string())
        .ok()
        .or_else(|| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok().map(|d| d.format("%Y-%m-%d 00:00").to_string()))
}

fn folder_id(fid: &str) -> Result<String> {
    let id = fid.strip_prefix('d').unwrap_or(fid);
    let id = if id.is_empty() { ROOT } else { id };
    if id == ROOT || id.chars().all(|c| c.is_ascii_digit()) { Ok(id.to_owned()) } else { Err(invalid_fid()) }
}

fn target(fid: &str) -> Result<Target> {
    let digits = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit());
    if let Some(id) = fid.strip_prefix('f') {
        return if digits(id) { Ok(Target::File(id.to_owned())) } else { Err(invalid_fid()) };
    }
    let id = folder_id(fid)?;
    if id == ROOT {
        return Err(AppError::Invalid("不能操作根目录".into()));
    }
    Ok(Target::Folder(id))
}

/// f_id / new_url 可能是完整地址，也可能只是短码，要拼上 is_newd 给的域名
fn share_url(raw: &str, domain: &str) -> Result<Url> {
    let invalid = || AppError::Api("蓝奏云返回的分享地址无效".into());
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(invalid());
    }
    let text = if raw.contains("://") {
        raw.to_owned()
    } else {
        let domain = domain.trim();
        let base = if domain.is_empty() {
            SHARE_FALLBACK.to_owned()
        } else if domain.contains("://") {
            domain.to_owned()
        } else {
            format!("https://{domain}")
        };
        let base = Url::parse(&base).map_err(|_| invalid())?;
        format!("{}/{}", base.origin().ascii_serialization(), raw.trim_start_matches('/'))
    };
    let url = Url::parse(&text).map_err(|_| invalid())?;
    if !is_trusted(&url) {
        return Err(invalid());
    }
    Ok(url)
}

/// 分享地址转成 lanzou_classic 认的 "classic:{主机}/{短码}"
fn share_key(url: &Url) -> Result<String> {
    let invalid = || AppError::Api("蓝奏云返回的分享地址无效".into());
    let host = url.host_str().ok_or_else(invalid)?;
    let id = url.path_segments().and_then(|mut s| s.rfind(|p| !p.is_empty())).ok_or_else(invalid)?;
    Ok(format!("{LANZOU_CLASSIC}{host}/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let html = "url : '/doupload.php?uid=4133097',\n data : { 'task':5, 'vei':'B1UH+VFB/VQgFB1JWAFo=' }";
        assert_eq!(scrape_tokens(html), Some(("4133097".into(), "B1UH+VFB/VQgFB1JWAFo=".into())));
        assert_eq!(scrape_tokens("<html>登录</html>"), None);
    }

    #[test]
    fn share_urls() {
        let url = share_url("iAbC123", "https://wwi.lanzoup.com").unwrap();
        assert_eq!(url.as_str(), "https://wwi.lanzoup.com/iAbC123");
        assert_eq!(share_key(&url).unwrap(), "classic:wwi.lanzoup.com/iAbC123");
        assert_eq!(share_url("/iX1", "").unwrap().as_str(), "https://pan.lanzoui.com/iX1");
        assert_eq!(share_url("iX1", "wwa.lanzn.com").unwrap().as_str(), "https://wwa.lanzn.com/iX1");
        assert!(share_url("https://evil.example.com/iX1", "").is_err());
        assert!(share_url("", "").is_err());
    }

    #[test]
    fn ids() {
        assert_eq!(folder_id("-1").unwrap(), "-1");
        assert_eq!(folder_id("d123").unwrap(), "123");
        assert!(folder_id("d12a").is_err());
        assert!(matches!(target("f42"), Ok(Target::File(id)) if id == "42"));
        assert!(matches!(target("d7"), Ok(Target::Folder(id)) if id == "7"));
        assert!(target("-1").is_err());
        assert!(target("f").is_err());
    }

    #[test]
    fn times() {
        let item = |t: &str| serde_json::json!({ "time": t });
        assert_eq!(item_time(&item("2024-05-06")), Some("2024-05-06 00:00".into()));
        assert_eq!(item_time(&item("2024-05-06 07:08:09")), Some("2024-05-06 07:08".into()));
        assert_eq!(item_time(&item("3 天前")), None);
    }

    #[test]
    fn recycle() {
        let html = r##"<form><input type="hidden" name="formhash" value="a1b2c3d4" />
            <table><tr><th>名称</th></tr>
            <tr><td><input type="checkbox" name="fd_sel_ids[]" value="77"><a href="#">&nbsp;资料</a></td><td>-</td><td>2024-05-06</td></tr>
            <!-- <tr><td><input name="fl_sel_ids[]" value="1"></td></tr> -->
            <tr><td><input type="checkbox" name="fl_sel_ids[]" value="901"><img src="images/filetype/zip.gif"/><a href="#">备份.zip</a></td><td>1.2 M</td><td>2024-05-07</td></tr>
            </table></form>"##;
        assert_eq!(formhash(html).as_deref(), Some("a1b2c3d4"));
        let items = parse_trash(html);
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].fid.as_str(), items[0].name.as_str(), items[0].is_dir), ("d77", "资料", true));
        assert_eq!(items[0].time.as_deref(), Some("2024-05-06 00:00"));
        assert_eq!((items[1].fid.as_str(), items[1].name.as_str()), ("f901", "备份.zip"));
        assert!(items[1].size.is_some());
        let picked = selection(&["f901".into(), "d77".into()]).unwrap();
        assert_eq!(picked, vec![("fl_sel_ids[]", "901".into()), ("fd_sel_ids[]", "77".into())]);
        assert_eq!(visible_text("<script>var a='成功'</script><p>还原失败</p>"), "还原失败");
    }

    #[test]
    fn compressed_body() {
        use std::io::Write;
        let json = br#"{"zt":1,"msgs":"/x"}"#;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(json).unwrap();
        let gz = gz.finish().unwrap();
        assert_eq!(decompress("", &gz), json);
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(json).unwrap();
        assert_eq!(decompress("deflate", &zlib.finish().unwrap()), json);
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        raw.write_all(json).unwrap();
        assert_eq!(decompress("deflate", &raw.finish().unwrap()), json);
        assert_eq!(decompress("", json), json);
    }

    #[test]
    fn errors() {
        let json = serde_json::json!({ "zt": 0, "info": "<b>文件名</b>不合法" });
        assert_eq!(api_error(&json).to_string(), "网盘接口返回错误：蓝奏云：文件名不合法");
    }
}
