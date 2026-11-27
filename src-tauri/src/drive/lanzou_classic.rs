//! 经典蓝奏云（lanzou*.com、lanzn.com 等）的匿名分享解析。
//!
//! 没有接口，只能抓分享页：文件夹分享用页面脚本里的参数调 filemoreajax.php 分页，
//! 文件用页面里的 sign 调 ajaxm.php 拿到跳转地址，再一路 HEAD 跟到真实直链。
//! 分享页和下载节点可能先回一个 acw_sc__v2 人机校验页，按固定算法算出 Cookie 后重放即可。
//! share_id 形如 "classic:{主机}/{短码}"，由 share_link 解析出来。

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use reqwest::header::{self, HeaderMap};
use reqwest::{Client, Method, RequestBuilder, Response, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{DownloadLink, DriveFile, OpenedShare, ShareDownload, public_url};
use crate::error::{AppError, Result};
use crate::share_link::LANZOU_CLASSIC;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                  Chrome/131.0.0.0 Safari/537.36";
/// 单文件分享在列表里的 fid
pub(super) const SELF_FILE: &str = "self";
const MAX_HOPS: usize = 8;
const MAX_FOLDER_PAGES: u32 = 500;
const MAX_PAGE_BYTES: usize = 2_000_000;
/// 连续翻页太快会被限流（zt=4）
const PAGE_DELAY: Duration = Duration::from_millis(250);
const RETRY_DELAY: Duration = Duration::from_millis(600);
/// 下载节点的确认页 2 秒后才放出按钮，提交太快会被拒
const VERIFY_DELAY: Duration = Duration::from_secs(2);
/// 下载节点要求带这个 Cookie
const DOWN_IP: (&str, &str) = ("down_ip", "1");

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

/// 域名族：lanzou*、lan[zs]o[ux]、lanzn，后缀 com/net/org/cn
static HOST: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:[a-z0-9-]+\.)*(?:lanzou[a-z]?|lan[zs]o[ux]|lanzn)\.(?:com|net|org|cn)$"));
static CHALLENGE: LazyLock<Regex> = LazyLock::new(|| re(r"\barg1\s*=\s*'([0-9A-Fa-f]{40})'"));
static IFRAME: LazyLock<Regex> = LazyLock::new(|| re(r#"<iframe[^>]+src=["']([^"']+)["']"#));
/// 下载接口文件名见过 ajaxm.php、ajaxfile.php、ajaxfiles.php
static AJAX_FILE: LazyLock<Regex> = LazyLock::new(|| re(r"ajax(?:m|files?)\.php\?file=(\d+)"));
static FILE_PARAM: LazyLock<Regex> = LazyLock::new(|| re(r"\bfile=(\d+)"));
static AJAX_SCRIPT_URL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"['"]?url['"]?\s*:\s*['"]((?:\./)?[^'"]*ajax(?:m|files?)\.php\?file=\d+[^'"]*)['"]"#));
static AJAX_ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| re(r#"https?://[^'"\s]+/ajax(?:m|files?)\.php\?file=\d+"#));
static FOLDER_URL: LazyLock<Regex> = LazyLock::new(|| re(r#"url\s*:\s*['"]([^'"]*filemoreajax\.php[^'"]*)['"]"#));
static DATA_OBJECT: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)\bdata\s*:\s*\{([^{}]*)\}"));
static JS_PROP: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?:['"]([A-Za-z_]\w*)['"]|([A-Za-z_]\w*))\s*:\s*('(?:\\.|[^'\\])*'|"(?:\\.|[^"\\])*"|[A-Za-z_]\w*|\d+)"#)
});
/// 带提取码的页面把 sign 拼在字符串里：'action=downprocess&sign='+变量名+'&p='+pwd
static CONCAT_SIGN: LazyLock<Regex> = LazyLock::new(|| re(r#"sign=['"]\s*\+\s*([A-Za-z_]\w*)"#));
static TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"<title>([^<]*)</title>"));
static TITLE_N: LazyLock<Regex> = LazyLock::new(|| re(r#"class=["']n["']>([^<]+)<"#));
static FILENAME: LazyLock<Regex> = LazyLock::new(|| re(r#"var\s+filename\s*=\s*['"]([^'"]+)['"]"#));
static PAGE_SIZE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:文件大小|大小)\s*[:：]\s*(?:<[^>]+>\s*)*([\d.]+\s*[KMGTkmgt]?)"));
static SIZE_TEXT: LazyLock<Regex> = LazyLock::new(|| re(r"([\d.]+)\s*([KMGTkmgt]?)"));

/// 分享访问凭据，前端原样传回；有 classic_url 字段才是经典蓝奏云的会话
#[derive(Serialize, Deserialize)]
pub struct ClassicSession {
    classic_url: String,
    pwd: String,
    needs_pwd: bool,
    /// 文件夹分享的分页请求；单文件分享为 None
    folder: Option<FolderQuery>,
    title: String,
    size: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FolderQuery {
    url: String,
    /// filemoreajax.php 的表单字段，不含 pg 和 pwd
    fields: Vec<(String, String)>,
}

pub fn session(text: &str) -> Option<ClassicSession> {
    serde_json::from_str(text).ok()
}

pub struct Classic {
    /// 不跟随跳转：分享页只在蓝奏云域名之间跳，直链都在 Location 里
    http: Client,
    /// 按主机记的 Cookie（人机校验的 acw_sc__v2、服务端下发的会话 Cookie）
    cookies: Mutex<HashMap<String, Vec<(String, String)>>>,
}

impl Classic {
    pub fn new() -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, cookies: Mutex::default() })
    }

    /// 不跟随跳转的客户端，优享版的直链接口也要用它读 302
    pub fn client(&self) -> &Client {
        &self.http
    }

    pub async fn open(&self, share_id: &str, pwd: Option<&str>) -> Result<OpenedShare> {
        let rest = share_id.strip_prefix(LANZOU_CLASSIC).ok_or_else(invalid_link)?;
        let (host, id) = rest.split_once('/').ok_or_else(invalid_link)?;
        if !HOST.is_match(host) || id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(invalid_link());
        }
        let (url, html) = self.fetch_page(&format!("https://{host}/{id}"), None).await?;
        let pwd = pwd.unwrap_or_default().trim().to_owned();
        let needs_pwd = page_needs_pwd(&html);
        if needs_pwd && pwd.is_empty() {
            return Err(AppError::Invalid("这个蓝奏云分享需要提取码".into()));
        }
        let is_folder = html.contains("filemoreajax") || html.contains("class=\"filemore\"") || html.contains("file_more");
        let folder = if is_folder { Some(folder_query(&url, &html).ok_or_else(parse_failed)?) } else { None };
        let session = ClassicSession {
            classic_url: url.to_string(),
            pwd,
            needs_pwd,
            folder,
            title: extract_title(&html),
            size: if is_folder { None } else { page_size(&html) },
        };
        // 文件夹先取一页，顺带校验提取码；单文件的提取码要到下载时才能校验
        if session.folder.is_some() {
            self.list_page(&session, 1).await?;
        }
        Ok(OpenedShare { title: session.title.clone(), session: serde_json::to_string(&session)?, root: String::new() })
    }

    /// 文件夹分享只列文件（接口不返回子文件夹）；单文件分享列出它自己
    pub async fn list(&self, session: &ClassicSession) -> Result<Vec<DriveFile>> {
        if session.folder.is_none() {
            return Ok(vec![DriveFile {
                fid: SELF_FILE.into(),
                name: session.title.clone(),
                is_dir: false,
                size: session.size,
                time: None,
            }]);
        }
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        for pg in 1..=MAX_FOLDER_PAGES {
            if pg > 1 {
                tokio::time::sleep(PAGE_DELAY).await;
            }
            let items = self.list_page(session, pg).await?;
            let mut added = 0;
            for item in &items {
                // 成员 id 可能是 "iXXXX?签名参数"：完整的留作 fid，下载时要用它打开成员自己的分享页
                let reference = item.get("id").and_then(Value::as_str).unwrap_or_default();
                let id = reference.split('?').next().unwrap_or_default();
                if id.is_empty() || !seen.insert(id.to_owned()) {
                    continue;
                }
                let name = ["name_all", "name"]
                    .iter()
                    .find_map(|k| item.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
                    .unwrap_or(id);
                files.push(DriveFile {
                    fid: reference.to_owned(),
                    name: unescape_html(name),
                    is_dir: false,
                    size: item.get("size").and_then(Value::as_str).and_then(parse_size),
                    // 时间是"3 天前"这类文字，格式和前端约定的不一致
                    time: None,
                });
                added += 1;
            }
            if added == 0 {
                break;
            }
        }
        Ok(files)
    }

    pub async fn download(&self, session: &ClassicSession, fid: &str) -> Result<ShareDownload> {
        let share_url = Url::parse(&session.classic_url).map_err(|_| invalid_link())?;
        let origin = share_url.origin().ascii_serialization();
        let member = fid != SELF_FILE;
        let (mut page_url, mut html) = if member {
            if session.folder.is_none() || fid.contains("://") {
                return Err(invalid_link());
            }
            let url = share_url.join(&format!("/{}", fid.trim_start_matches('/'))).map_err(|_| invalid_link())?;
            self.fetch_page(url.as_str(), Some(&session.classic_url)).await?
        } else {
            self.fetch_page(&session.classic_url, None).await?
        };
        // 下载参数通常在同源的 iframe 里，页面上可能还有别的域名的广告 iframe
        let frame = IFRAME
            .captures_iter(&html)
            .filter_map(|c| page_url.join(&c[1]).ok())
            .find(|u| u.host_str() == page_url.host_str());
        if let Some(frame) = frame {
            let referer = page_url.to_string();
            (page_url, html) = self.fetch_page(frame.as_str(), Some(&referer)).await?;
        }
        let file_id = capture(&AJAX_FILE, &html).or_else(|| capture(&FILE_PARAM, &html)).ok_or_else(parse_failed)?;
        // 要不要走提取码分支看页面本身：文件夹成员页一般不再要提取码
        let with_pwd = html.contains("function down_p(") || (!member && session.needs_pwd);
        if with_pwd && session.pwd.is_empty() {
            return Err(AppError::Invalid("这个蓝奏云分享需要提取码".into()));
        }
        let pwd = with_pwd.then_some(session.pwd.as_str());
        let json = match self.down_process(&html, &page_url, &file_id, pwd, &origin).await {
            // 页面上没认出提取码输入框，服务端却说提取码不对：手里有提取码就按提取码分支再试一次
            Err(AppError::Invalid(message)) if !with_pwd && !session.pwd.is_empty() && message.contains("提取码") => {
                eprintln!("[allpan] 蓝奏云分享页没认出提取码输入框，改按提取码分支重试");
                self.down_process(&html, &page_url, &file_id, Some(session.pwd.as_str()), &origin).await?
            }
            other => other?,
        };
        let dom = json.get("dom").and_then(Value::as_str).unwrap_or_default();
        let rel = json.get("url").and_then(Value::as_str).unwrap_or_default();
        if dom.is_empty() || rel.is_empty() || rel.starts_with('/') || rel.contains("://") {
            return Err(parse_failed());
        }
        let dom = Url::parse(dom).map_err(|_| parse_failed())?;
        let jump = format!("{}://{}/file/{rel}", dom.scheme(), dom.host_str().ok_or_else(parse_failed)?);
        let (url, size) = self.resolve_direct(&jump, &origin).await?;
        public_url(url.as_str())?;
        let cookie = self.cookie_header(url.host_str().unwrap_or_default(), &[DOWN_IP]);
        Ok(ShareDownload {
            link: DownloadLink {
                url: url.to_string(),
                size,
                headers: vec![("Referer", format!("{origin}/")), ("Cookie", cookie)],
            },
            cleanup: None,
        })
    }

    /// 调下载接口（action=downprocess）；pwd 有值走提取码分支（p + kd），否则走 websign 分支
    async fn down_process(&self, html: &str, page_url: &Url, file_id: &str, pwd: Option<&str>, origin: &str) -> Result<Value> {
        // 接口地址只按页面本身判断：重试换成提取码分支时也要发到同一个接口（猜出来的 ajaxfile.php 会回 407）
        let ajax = ajax_url(html, page_url, file_id, page_needs_pwd(html))?;
        let fields = download_fields(html, pwd)?;
        let json = self.form_post(&ajax, &fields, page_url.as_str(), origin).await?;
        if zt(&json) != 1 {
            eprintln!(
                "[allpan] 蓝奏云下载接口拒绝（{}提取码，{}）：{json}",
                if pwd.is_some() { "带" } else { "不带" },
                ajax.path(),
            );
            // 只记字段名和长度（不记提取码），外加页面里构造下载请求的那段脚本，方便对照
            let sent: Vec<String> = fields.iter().map(|(k, v)| format!("{k}({}位)", v.chars().count())).collect();
            eprintln!(
                "[allpan] 蓝奏云下载请求页面 {}，发送字段 {}；页面脚本：{}",
                page_url.path(),
                sent.join(", "),
                script_snippet(html),
            );
            return Err(info_error(&json));
        }
        Ok(json)
    }

    async fn list_page(&self, session: &ClassicSession, pg: u32) -> Result<Vec<Value>> {
        let folder = session.folder.as_ref().ok_or_else(parse_failed)?;
        let url = Url::parse(&folder.url).map_err(|_| parse_failed())?;
        let origin = Url::parse(&session.classic_url).map_err(|_| invalid_link())?.origin().ascii_serialization();
        let mut fields: Vec<(String, String)> =
            folder.fields.iter().filter(|(k, _)| k != "pg" && k != "pwd").cloned().collect();
        fields.push(("pwd".into(), session.pwd.clone()));
        fields.push(("pg".into(), pg.to_string()));
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(RETRY_DELAY * (attempt + 1)).await;
            }
            let body = self.form_post(&url, &fields, &session.classic_url, &origin).await?;
            match zt(&body) {
                1 => return Ok(body.get("text").and_then(Value::as_array).cloned().unwrap_or_default()),
                // 没有更多了
                2 => return Ok(Vec::new()),
                3 => return Err(AppError::Invalid("蓝奏云提取码不正确".into())),
                // 太频繁：同一页退避后重试
                4 => continue,
                _ => return Err(info_error(&body)),
            }
        }
        Err(too_frequent())
    }

    /// 从跳转地址一路 HEAD 到真实直链；中途可能遇到人机校验页或"验证并下载"确认页
    async fn resolve_direct(&self, jump: &str, origin: &str) -> Result<(Url, Option<u64>)> {
        let mut url = Url::parse(jump).map_err(|_| unavailable())?;
        let referer = format!("{origin}/");
        let mut challenged = HashSet::new();
        let mut verified = HashSet::new();
        for _ in 0..MAX_HOPS {
            let host = url.host_str().ok_or_else(unavailable)?.to_owned();
            let response = self.request(Method::HEAD, &url, &referer, &[DOWN_IP]).send().await?;
            self.remember_cookies(&host, &response);
            let status = response.status().as_u16();
            match status {
                300..=399 => url = location(&url, &response)?,
                200 | 206 => {
                    let is_html = response
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|t| t.contains("text/html"));
                    if !is_html {
                        let size = match header_size(status, response.headers()) {
                            Some(size) => Some(size),
                            None => self.range_size(&url, &referer).await,
                        };
                        return Ok((url, size));
                    }
                    // 下载节点也可能回压缩过的页面，不解开就认不出人机校验
                    let page = self.request(Method::GET, &url, &referer, &[DOWN_IP]).send().await?;
                    let page_status = page.status().as_u16();
                    let body = super::lanzou_pc::read_text(page).await?;
                    let describe = |why: &str| {
                        let head: String = body.chars().take(400).collect();
                        eprintln!(
                            "[allpan] 蓝奏云直链节点 {host}{} {why}（HEAD {status}，GET {page_status}）：{}",
                            url.path(),
                            head.replace(['\n', '\r'], " "),
                        );
                    };
                    if let Some(cookie) = challenge_cookie(&body) {
                        if !challenged.insert(host.clone()) {
                            describe("带上校验 Cookie 后仍然回人机校验页");
                            return Err(verify_required());
                        }
                        self.set_cookie(&host, "acw_sc__v2", &cookie);
                        continue;
                    }
                    if body.contains("验证并下载") && verified.insert(host.clone()) {
                        url = self.submit_verify(&url, &body).await?;
                        continue;
                    }
                    describe("返回了认不出的页面");
                    return Err(verify_required());
                }
                403 | 404 | 410 => return Err(AppError::Api("蓝奏云下载地址已失效，请重试".into())),
                429 => return Err(too_frequent()),
                _ => {
                    // 有的节点不支持 HEAD，用 Range GET 再试
                    if let Some(size) = self.range_size(&url, &referer).await {
                        return Ok((url, Some(size)));
                    }
                    return Err(unavailable());
                }
            }
        }
        Err(AppError::Api("蓝奏云直链跳转次数过多".into()))
    }

    /// 提交"验证并下载"，返回新的地址
    async fn submit_verify(&self, node: &Url, html: &str) -> Result<Url> {
        let objects = data_objects(html);
        let data = objects.iter().find(|o| o.contains_key("file"));
        let file = data.and_then(|o| o.get("file").cloned()).or_else(|| input_value(html, "file")).ok_or_else(verify_required)?;
        let sign = data
            .and_then(|o| o.get("sign").cloned())
            .or_else(|| js_var(html, "sign"))
            .or_else(|| input_value(html, "sign"))
            .ok_or_else(verify_required)?;
        tokio::time::sleep(VERIFY_DELAY).await;
        let ajax = node.join("ajax.php").map_err(|_| unavailable())?;
        let fields = vec![("file".into(), file), ("el".into(), "2".into()), ("sign".into(), sign)];
        let json = self.form_post(&ajax, &fields, node.as_str(), &node.origin().ascii_serialization()).await?;
        // zt != 1 时 url 字段是错误文案
        let url = json.get("url").and_then(Value::as_str).unwrap_or_default();
        if zt(&json) != 1 || url.is_empty() {
            return Err(AppError::Api(if url.is_empty() { "蓝奏云下载验证失败".into() } else { format!("蓝奏云：{url}") }));
        }
        if url == "?SignError" {
            return Err(AppError::Api("蓝奏云下载验证已过期，请重试".into()));
        }
        node.join(url).map_err(|_| unavailable())
    }

    /// 抓分享页：只在蓝奏云域名之间跟随跳转，遇到人机校验算好 Cookie 重放
    async fn fetch_page(&self, url: &str, referer: Option<&str>) -> Result<(Url, String)> {
        let mut current = Url::parse(url).map_err(|_| invalid_link())?;
        let mut challenged = HashSet::new();
        for _ in 0..MAX_HOPS {
            if !is_trusted(&current) {
                return Err(invalid_link());
            }
            let host = current.host_str().unwrap_or_default().to_owned();
            let referer = referer.map_or_else(|| current.to_string(), str::to_owned);
            let response = self.request(Method::GET, &current, &referer, &[]).send().await?;
            self.remember_cookies(&host, &response);
            let status = response.status();
            if status.is_redirection() {
                current = location(&current, &response)?;
                continue;
            }
            if status.as_u16() == 429 {
                return Err(too_frequent());
            }
            let encoding = response
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let bytes = response.bytes().await?;
            if bytes.len() > MAX_PAGE_BYTES {
                return Err(AppError::Api("蓝奏云分享页过大，无法解析".into()));
            }
            let body = String::from_utf8_lossy(&super::lanzou_pc::decompress(&encoding, &bytes)).into_owned();
            if let Some(cookie) = challenge_cookie(&body) {
                if !challenged.insert(host.clone()) {
                    return Err(verify_required());
                }
                self.set_cookie(&host, "acw_sc__v2", &cookie);
                continue;
            }
            if !status.is_success() {
                return Err(AppError::Api(format!("蓝奏云分享页打开失败（HTTP {status}）")));
            }
            if ["文件取消分享", "文件已取消", "文件不存在", "来晚啦"].iter().any(|m| body.contains(m)) {
                return Err(AppError::Api("蓝奏云分享已取消或不存在".into()));
            }
            if body.contains("请求过于频繁") {
                return Err(too_frequent());
            }
            return Ok((current, body));
        }
        Err(AppError::Api("蓝奏云分享页跳转次数过多".into()))
    }

    async fn form_post(&self, url: &Url, fields: &[(String, String)], referer: &str, origin: &str) -> Result<Value> {
        if !is_trusted(url) {
            return Err(AppError::Api("蓝奏云接口地址异常".into()));
        }
        let response = self
            .request(Method::POST, url, referer, &[])
            .header(header::ORIGIN, origin)
            .header("X-Requested-With", "XMLHttpRequest")
            .form(fields)
            .send()
            .await?;
        self.remember_cookies(url.host_str().unwrap_or_default(), &response);
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(too_frequent());
        }
        let body = super::lanzou_pc::read_text(response).await?;
        serde_json::from_str(&body).map_err(|_| {
            let head: String = body.chars().take(300).collect();
            eprintln!("[allpan] 蓝奏云接口 {} 返回的不是 JSON（HTTP {status}）：{head}", url.path());
            if body.trim_start().starts_with('<') {
                AppError::Api("蓝奏云返回了验证页面，请稍后重试".into())
            } else {
                AppError::Api(format!("蓝奏云解析接口返回异常（HTTP {status}）"))
            }
        })
    }

    async fn range_size(&self, url: &Url, referer: &str) -> Option<u64> {
        let response =
            self.request(Method::GET, url, referer, &[DOWN_IP]).header(header::RANGE, "bytes=0-0").send().await.ok()?;
        content_range_total(response.headers())
    }

    fn request(&self, method: Method, url: &Url, referer: &str, extra_cookies: &[(&str, &str)]) -> RequestBuilder {
        let mut builder = self
            .http
            .request(method, url.clone())
            .header(header::USER_AGENT, UA)
            .header(header::REFERER, referer)
            .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
        let cookie = self.cookie_header(url.host_str().unwrap_or_default(), extra_cookies);
        if !cookie.is_empty() {
            builder = builder.header(header::COOKIE, cookie);
        }
        builder
    }

    fn set_cookie(&self, host: &str, name: &str, value: &str) {
        let mut jar = self.cookies.lock().expect("cookie lock");
        let list = jar.entry(host.to_owned()).or_default();
        list.retain(|(n, _)| n != name);
        list.push((name.to_owned(), value.to_owned()));
    }

    fn cookie_header(&self, host: &str, extra: &[(&str, &str)]) -> String {
        let jar = self.cookies.lock().expect("cookie lock");
        let mut parts: Vec<String> = extra.iter().map(|(n, v)| format!("{n}={v}")).collect();
        if let Some(list) = jar.get(host) {
            parts.extend(
                list.iter().filter(|(n, _)| !extra.iter().any(|(e, _)| e == n)).map(|(n, v)| format!("{n}={v}")),
            );
        }
        parts.join("; ")
    }

    fn remember_cookies(&self, host: &str, response: &Response) {
        for value in response.headers().get_all(header::SET_COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            let pair = text.split(';').next().unwrap_or_default();
            if let Some((name, value)) = pair.split_once('=') {
                let name = name.trim();
                if !name.is_empty() {
                    self.set_cookie(host, name, value.trim());
                }
            }
        }
    }
}

fn invalid_link() -> AppError {
    AppError::Invalid("蓝奏云分享链接无效".into())
}

fn too_frequent() -> AppError {
    AppError::Api("蓝奏云请求太频繁，请稍后再试".into())
}

fn verify_required() -> AppError {
    AppError::Api("蓝奏云要求人机验证，暂时无法自动解析，请稍后再试".into())
}

fn parse_failed() -> AppError {
    AppError::Api("蓝奏云分享页解析失败，页面格式可能变了".into())
}

fn missing_params() -> AppError {
    AppError::Api("蓝奏云分享页里没有找到下载参数".into())
}

fn unavailable() -> AppError {
    AppError::Api("没有拿到蓝奏云的下载地址".into())
}

/// 接口的 inf 字段是中文原因，按关键词归类
fn info_error(json: &Value) -> AppError {
    let inf = json.get("inf").and_then(Value::as_str).unwrap_or_default();
    let has = |words: &[&str]| words.iter().any(|w| inf.contains(w));
    if has(&["密码", "提取码"]) {
        AppError::Invalid("蓝奏云提取码不正确".into())
    } else if has(&["不存在", "取消", "过期", "删除"]) {
        AppError::Api("蓝奏云分享已取消或不存在".into())
    } else if has(&["频繁", "次数", "稍后"]) {
        too_frequent()
    } else if !inf.is_empty() {
        AppError::Api(format!("蓝奏云：{inf}"))
    } else {
        parse_failed()
    }
}

/// zt 可能是数字也可能是字符串
pub(super) fn zt(json: &Value) -> i64 {
    match json.get("zt") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(-1),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(-1),
        _ => -1,
    }
}

/// 分享页、下载接口只允许在蓝奏云自己的域名上（下载接口可能在 woozooo.com）
pub(super) fn is_trusted(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    matches!(url.scheme(), "http" | "https")
        && (HOST.is_match(&host) || host == "woozooo.com" || host.ends_with(".woozooo.com"))
}

fn location(base: &Url, response: &Response) -> Result<Url> {
    let value = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(unavailable)?;
    base.join(value).map_err(|_| unavailable())
}

fn content_range_total(headers: &HeaderMap) -> Option<u64> {
    headers.get(header::CONTENT_RANGE)?.to_str().ok()?.rsplit('/').next()?.trim().parse().ok()
}

/// HEAD 响应里的文件大小：优先 Content-Range 的总长，200 时才信 Content-Length
fn header_size(status: u16, headers: &HeaderMap) -> Option<u64> {
    content_range_total(headers)
        .or_else(|| {
            if status != 200 {
                return None;
            }
            headers.get(header::CONTENT_LENGTH)?.to_str().ok()?.trim().parse().ok()
        })
        .filter(|size| *size > 0)
}

fn capture(pattern: &Regex, text: &str) -> Option<String> {
    pattern.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str().to_owned())
}

/// `var name = '…'` 或 `name = '…'`；值里不能有 + 和空白，避免把 'a='+b+'' 这种拼接当成值
fn js_var(html: &str, name: &str) -> Option<String> {
    let pattern = Regex::new(&format!(r#"\b{}\s*=\s*['"]([^'"\s+]*)['"]"#, regex::escape(name))).ok()?;
    capture(&pattern, html)
}

fn input_value(html: &str, name: &str) -> Option<String> {
    let name = regex::escape(name);
    [
        format!(r#"<input[^>]*name=["']{name}["'][^>]*value=["']([^"']*)["']"#),
        format!(r#"<input[^>]*value=["']([^"']*)["'][^>]*name=["']{name}["']"#),
    ]
    .iter()
    .find_map(|p| Regex::new(p).ok().and_then(|r| capture(&r, html)))
}

/// 页面里 `data : { … }` 形式的 JS 对象；值是变量名时到同一页面里找它的定义
fn data_objects(html: &str) -> Vec<HashMap<String, String>> {
    DATA_OBJECT.captures_iter(html).map(|c| js_properties(&c[1], html)).collect()
}

fn js_properties(source: &str, page: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    for c in JS_PROP.captures_iter(source) {
        let Some(key) = c.get(1).or_else(|| c.get(2)) else { continue };
        let raw = &c[3];
        let value = if raw.starts_with('\'') || raw.starts_with('"') {
            raw[1..raw.len() - 1].to_owned()
        } else if raw.chars().all(|ch| ch.is_ascii_digit()) {
            raw.to_owned()
        } else {
            // 变量引用，找不到定义的（比如页码变量）跳过
            let Some(value) = js_var(page, raw) else { continue };
            value
        };
        props.insert(key.as_str().to_owned(), value);
    }
    props
}

/// 页面里 downprocess 前后各 400 字，压成一行；找不到就给开头 800 字
fn script_snippet(html: &str) -> String {
    let mut parts = Vec::new();
    for (i, _) in html.match_indices("downprocess").take(4) {
        let start = html[..i].char_indices().rev().nth(400).map_or(0, |(p, _)| p);
        let end = html[i..].char_indices().nth(400).map_or(html.len(), |(p, _)| i + p);
        parts.push(html[start..end].replace(['\n', '\r'], " "));
    }
    if parts.is_empty() {
        html.chars().take(800).collect::<String>().replace(['\n', '\r'], " ")
    } else {
        parts.join(" …… ")
    }
}

fn page_needs_pwd(html: &str) -> bool {
    ["id=\"pwd\"", "id=\"pwbox\"", "input_password", "function down_p("].iter().any(|m| html.contains(m))
}

/// 文件夹分享的分页请求：优先用脚本里带 lx/fid 的 data 对象，旧模板退回 var 变量
fn folder_query(page: &Url, html: &str) -> Option<FolderQuery> {
    let fields: Vec<(String, String)> = match data_objects(html).into_iter().rev().find(|o| o.contains_key("fid") && o.contains_key("lx")) {
        Some(object) => {
            let mut fields: Vec<_> = object.into_iter().collect();
            fields.sort();
            fields
        }
        None => {
            let mut fields = Vec::new();
            for name in ["lx", "fid", "t", "k"] {
                fields.push((name.to_owned(), js_var(html, name)?));
            }
            fields
        }
    };
    let path = capture(&FOLDER_URL, html).unwrap_or_else(|| "/filemoreajax.php".into());
    let url = page.join(&path).ok()?;
    Some(FolderQuery { url: url.to_string(), fields })
}

/// 下载接口地址：脚本里显式给的（可能跨域到 woozooo）→ domain1/domain2 → 页面里的绝对地址 → 同源猜测
fn ajax_url(html: &str, page: &Url, file_id: &str, with_pwd: bool) -> Result<Url> {
    let candidate = capture(&AJAX_SCRIPT_URL, html)
        .or_else(|| js_var(html, "domain1").filter(|d| d.contains("/ajax")))
        .or_else(|| js_var(html, "domain2").filter(|d| d.contains("/ajax")))
        .or_else(|| AJAX_ABSOLUTE.find(html).map(|m| m.as_str().to_owned()))
        .unwrap_or_else(|| format!("/{}.php?file={file_id}", if with_pwd { "ajaxfile" } else { "ajaxm" }));
    let url = page.join(&candidate).map_err(|_| parse_failed())?;
    if !is_trusted(&url) {
        return Err(AppError::Api("蓝奏云下载接口地址异常".into()));
    }
    Ok(url)
}

/// ajaxm.php 的表单：新模板的参数在 data 对象里（页面里常有注释掉的诱饵对象，取最后一个），旧模板是 var
fn download_fields(html: &str, pwd: Option<&str>) -> Result<Vec<(String, String)>> {
    let objects = data_objects(html);
    let down = objects.iter().rev().find(|o| {
        o.get("action").is_some_and(|a| a == "downprocess") && o.get("sign").is_some_and(|s| !s.is_empty())
    });
    let sign = down
        .and_then(|o| o.get("sign").cloned())
        .or_else(|| js_var(html, "wp_sign"))
        .or_else(|| capture(&CONCAT_SIGN, html).and_then(|name| js_var(html, &name)))
        .or_else(|| js_var(html, "sign"))
        .or_else(|| input_value(html, "sign"))
        .filter(|s| !s.is_empty())
        .ok_or_else(missing_params)?;
    let mut fields = vec![("action".to_owned(), "downprocess".to_owned()), ("sign".to_owned(), sign)];
    if let Some(pwd) = pwd {
        fields.push(("p".into(), pwd.to_owned()));
        fields.push(("kd".into(), "1".into()));
        return Ok(fields);
    }
    let signs = js_var(html, "ajaxdata").or_else(|| down.and_then(|o| o.get("signs").cloned())).unwrap_or_default();
    // key 为空服务端必拒，直接报缺参数
    let key = down
        .and_then(|o| o.get("websignkey").cloned())
        .filter(|k| !k.is_empty())
        .or_else(|| Some(signs.clone()).filter(|s| !s.is_empty()))
        .or_else(|| js_var(html, "websignkey"))
        .or_else(|| input_value(html, "websignkey"))
        .filter(|k| !k.is_empty())
        .ok_or_else(missing_params)?;
    if !signs.is_empty() {
        fields.push(("signs".into(), signs));
    }
    fields.push(("websignkey".into(), key));
    let websign = down.and_then(|o| o.get("websign").cloned()).or_else(|| js_var(html, "websign"));
    fields.push(("websign".into(), websign.unwrap_or_default()));
    fields.push(("kd".into(), "1".into()));
    fields.push(("ves".into(), "1".into()));
    Ok(fields)
}

/// 人机校验页给 40 位十六进制 arg1：按固定位置重排后和掩码逐字节异或，就是 acw_sc__v2
pub(super) fn challenge_cookie(html: &str) -> Option<String> {
    const POS: [usize; 40] = [
        15, 35, 29, 24, 33, 16, 1, 38, 10, 9, 19, 31, 40, 27, 22, 23, 25, 13, 6, 11, 39, 18, 20, 8, 14, 21, 32, 26, 2,
        30, 7, 4, 17, 5, 3, 28, 34, 37, 12, 36,
    ];
    const MASK: &str = "3000176000856006061501533003690027800375";
    let arg1 = capture(&CHALLENGE, html)?;
    let shuffled: String = POS.iter().map(|p| char::from(arg1.as_bytes()[p - 1])).collect();
    let a = hex::decode(shuffled).ok()?;
    let b = hex::decode(MASK).ok()?;
    Some(hex::encode(a.iter().zip(&b).map(|(x, y)| x ^ y).collect::<Vec<u8>>()))
}

fn extract_title(html: &str) -> String {
    if let Some(title) = capture(&TITLE, html) {
        let clean = unescape_html(title.replace(" - 蓝奏云", "").replace("蓝奏云", "").trim());
        if !clean.is_empty() && !clean.contains("密码") {
            return clean;
        }
    }
    capture(&TITLE_N, html)
        .or_else(|| capture(&FILENAME, html))
        .map(|t| unescape_html(t.trim()))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "蓝奏云分享".into())
}

pub(super) fn unescape_html(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn page_size(html: &str) -> Option<u64> {
    capture(&PAGE_SIZE, html).and_then(|s| parse_size(&s))
}

/// "1.5 M"、"300 K" 这类展示大小
pub(super) fn parse_size(text: &str) -> Option<u64> {
    let c = SIZE_TEXT.captures(text)?;
    let value: f64 = c[1].parse().ok()?;
    let factor: f64 = match c[2].to_ascii_uppercase().as_str() {
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    let size = (value * factor) as u64;
    (size > 0).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        for host in ["www.lanzoui.com", "x.lanzn.com", "pan.lanzous.com", "wwa.lansox.com", "lanzoux.cn"] {
            assert!(HOST.is_match(host), "{host}");
        }
        for host in ["www.ilanzou.com", "lanzou.com.evil.net", "evil.com"] {
            assert!(!HOST.is_match(host), "{host}");
        }
        assert!(is_trusted(&Url::parse("https://apifile.woozooo.com/ajaxm.php?file=1").unwrap()));
        assert!(!is_trusted(&Url::parse("https://127.0.0.1/ajaxm.php").unwrap()));
    }

    #[test]
    fn challenge() {
        let html = "<script>var arg1='0123456789ABCDEF0123456789ABCDEF01234567';</script>";
        let cookie = challenge_cookie(html).unwrap();
        assert_eq!(cookie.len(), 40);
        assert!(cookie.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(challenge_cookie(html), Some(cookie));
        assert_eq!(challenge_cookie("<html>正常页面</html>"), None);
    }

    #[test]
    fn folder_params() {
        let html = r#"<script>var ib5ak = '1700000000';var _hhhq = 'abcdef';var pgs;
            $.ajax({ type : 'post', url : '/filemoreajax.php?file=123',
              data : { 'lx':2, 'fid':123, 'uid':'456', 'pg':pgs, 'rep':'0', 't':ib5ak, 'k':_hhhq, 'up':1 },
              dataType : 'json' });</script>"#;
        let q = folder_query(&Url::parse("https://www.lanzoui.com/b0abc").unwrap(), html).unwrap();
        assert_eq!(q.url, "https://www.lanzoui.com/filemoreajax.php?file=123");
        let get = |k: &str| q.fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("t"), Some("1700000000"));
        assert_eq!(get("k"), Some("abcdef"));
        assert_eq!(get("lx"), Some("2"));
        assert_eq!(get("pg"), None);
    }

    #[test]
    fn download_params() {
        let html = r#"var wsk_sign = 'c20230201';var ciucjdsdc = '';var ajaxdata = '?ctdf';
            //data : { 'action':'downprocess','sign':'DECOY' }
            $.ajax({ type : 'post', url : '/ajaxm.php?file=99',
              data : { 'action':'downprocess','signs':ajaxdata,'sign':'XYZ_123','websign':ciucjdsdc,'websignkey':wsk_sign,'ves':1,'kd':1 } });"#;
        let page = Url::parse("https://x.lanzn.com/fn?abc").unwrap();
        assert_eq!(ajax_url(html, &page, "99", false).unwrap().as_str(), "https://x.lanzn.com/ajaxm.php?file=99");
        let fields = download_fields(html, None).unwrap();
        let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("sign"), Some("XYZ_123"));
        assert_eq!(get("signs"), Some("?ctdf"));
        assert_eq!(get("websignkey"), Some("c20230201"));
        assert_eq!(get("websign"), Some(""));
    }

    #[test]
    fn password_sign() {
        let html = r#"function down_p(){ var pwd = $('#pwd').val();
            $.ajax({ url : '/ajaxm.php?file=7', data : 'action=downprocess&sign='+skdklds+'&p='+pwd+'&kd=1' }); }
            var skdklds = 'REAL_SIGN';"#;
        assert!(page_needs_pwd(html));
        let fields = download_fields(html, Some("ab12")).unwrap();
        assert_eq!(fields[1], ("sign".to_owned(), "REAL_SIGN".to_owned()));
        assert!(fields.contains(&("p".to_owned(), "ab12".to_owned())));
    }

    #[test]
    fn ajaxfiles_endpoint() {
        let html = r#"var wp_sign = 'AmRbZQs6'; var ajaxdata = 'RnEK'; var kdns =1;
            $.ajax({ type : 'post', url : '/ajaxfiles.php?file=333417922',
            data : { 'action':'downprocess','websignkey':ajaxdata,'signs':ajaxdata,'sign':wp_sign,'websign':'','kd':kdns,'ves':1 } });"#;
        let page = Url::parse("https://wwi.lanzoup.com/fn").unwrap();
        assert_eq!(capture(&AJAX_FILE, html).as_deref(), Some("333417922"));
        let url = ajax_url(html, &page, "333417922", false).unwrap();
        assert_eq!(url.path(), "/ajaxfiles.php");
        assert_eq!(url.query(), Some("file=333417922"));
        let fields = download_fields(html, None).unwrap();
        assert!(fields.contains(&("sign".to_owned(), "AmRbZQs6".to_owned())));
        assert!(fields.contains(&("websignkey".to_owned(), "RnEK".to_owned())));
    }

    #[test]
    fn page_text() {
        assert_eq!(parse_size("1.5 M"), Some(1_572_864));
        assert_eq!(parse_size("300 K"), Some(307_200));
        assert_eq!(parse_size("未知"), None);
        assert_eq!(page_size("<span class=\"p7\">文件大小：</span>2 M<br>"), Some(2 * 1024 * 1024));
        assert_eq!(extract_title("<title>报告 &amp; 附件.zip - 蓝奏云</title>"), "报告 & 附件.zip");
        assert_eq!(extract_title("<title>文件</title><div class=\"n\">a.txt</div>"), "文件");
        assert_eq!(extract_title("<html></html>"), "蓝奏云分享");
        assert_eq!(zt(&serde_json::json!({ "zt": "4" })), 4);
    }
}
