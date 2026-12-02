mod alipan;
pub mod alipan_qr;
mod baidu;
mod c139;
mod box_drive;
mod baidu_open;
mod dropbox;
mod google;
mod guangya;
mod lanzou;
mod lanzou_classic;
mod lanzou_pc;
mod onedrive;
mod pan115;
mod pan115_crypto;
mod pan123;
mod quark;
mod tianyi;
pub mod sms_login;
pub mod web_qr;
mod webdav;
pub mod xunlei;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Local};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{AppError, Result};
use crate::secrets::Credentials;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveKind {
    Alipan,
    Baidu,
    Pan115,
    Pan123,
    Quark,
    Uc,
    Lanzou,
    /// 经典版蓝奏云（lanzou.com / woozooo.com），和优享版是两套账号
    LanzouClassic,
    Xunlei,
    C139,
    Guangya,
    /// 天翼云盘（cloud.189.cn，主站已迁移到 cloud.dlife.cn）
    Tianyi,
    /// OneDrive（Microsoft Graph，浏览器 OAuth 授权登录）
    Onedrive,
    /// Dropbox（REST v2，浏览器 OAuth 授权登录）
    Dropbox,
    /// 百度网盘开放平台（官方 xpan API，OAuth 授权 + 用户自有应用凭据）
    BaiduOpen,
    /// Box（REST v2，浏览器 OAuth 授权登录）
    Box,
    /// Google Drive（浏览器 OAuth 授权登录）
    Gdrive,
    Webdav,
    Local,
}

impl DriveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alipan => "alipan",
            Self::Baidu => "baidu",
            Self::Pan115 => "pan115",
            Self::Pan123 => "pan123",
            Self::Quark => "quark",
            Self::Uc => "uc",
            Self::Lanzou => "lanzou",
            Self::LanzouClassic => "lanzouclassic",
            Self::Xunlei => "xunlei",
            Self::C139 => "c139",
            Self::Guangya => "guangya",
            Self::Tianyi => "tianyi",
            Self::Onedrive => "onedrive",
            Self::Dropbox => "dropbox",
            Self::BaiduOpen => "baiduopen",
            Self::Box => "box",
            Self::Gdrive => "gdrive",
            Self::Webdav => "webdav",
            Self::Local => "local",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Alipan => "阿里云盘",
            Self::Baidu => "百度网盘",
            Self::Pan115 => "115 网盘",
            Self::Pan123 => "123 云盘",
            Self::Quark => "夸克网盘",
            Self::Uc => "UC 网盘",
            Self::Lanzou => "蓝奏云",
            Self::LanzouClassic => "蓝奏云经典版",
            Self::Xunlei => "迅雷云盘",
            Self::C139 => "移动云盘",
            Self::Guangya => "光鸭云盘",
            Self::Tianyi => "天翼云盘",
            Self::Onedrive => "OneDrive",
            Self::Dropbox => "Dropbox",
            Self::BaiduOpen => "百度网盘（开放平台）",
            Self::Box => "Box",
            Self::Gdrive => "Google Drive",
            Self::Webdav => "WebDAV",
            Self::Local => "本地磁盘",
        }
    }

    /// 与前端 DRIVE_KINDS 的 rootFid 一致
    pub fn root_fid(self) -> &'static str {
        match self {
            Self::Alipan => "root",
            Self::Baidu => "/",
            Self::Pan115 => "0",
            Self::Pan123 => "0",
            Self::Quark => "0",
            Self::Uc => "0",
            Self::Lanzou => "d-1",
            Self::LanzouClassic => "-1",
            Self::Xunlei => "0",
            Self::C139 => "/",
            Self::Guangya => "root",
            Self::Tianyi => "-11",
            Self::Onedrive => "root",
            Self::Dropbox => "root",
            Self::BaiduOpen => "/",
            Self::Box => "0",
            Self::Gdrive => "root",
            Self::Webdav => "/",
            Self::Local => "",
        }
    }
}

/// 与前端 DriveFile 对齐。fid 是驱动自定义的不透明标识，前端只负责原样传回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub fid: String,
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    /// 本地时间，格式 "YYYY-MM-DD HH:mm"，与前端 formatTime 一致
    pub time: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Quota {
    pub used: u64,
    pub total: u64,
}

/// 临时下载地址；请求时必须带上 headers（如阿里云盘要求的 Referer）
#[derive(Clone)]
pub struct DownloadLink {
    pub url: String,
    pub size: Option<u64>,
    pub headers: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareOptions {
    /// None 表示永久有效
    pub expire_days: Option<u32>,
    /// 4 位提取码；None 表示不设提取码
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    pub url: String,
    pub password: Option<String>,
    /// 本地时间 "YYYY-MM-DD HH:mm"；None 表示永久有效
    pub expires_at: Option<String>,
    /// 非致命提示（如 115 的有效期档位设置失败）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// 打开的分享。session 由驱动自定义（序列化的分享访问凭据），前端原样传回
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenedShare {
    pub title: String,
    pub session: String,
    /// 分享根目录的 fid
    pub root: String,
}

/// 分享中心：我创建的一条分享（字段按网盘实际返回尽力填充）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareRecord {
    /// 各网盘自己的分享 id（取消分享时用）
    pub share_id: String,
    /// 标题（通常是分享的源路径或文件名）
    pub title: String,
    /// 分享链接（网盘不返回就留空）
    pub url: String,
    /// 创建时间（显示串）
    pub created: Option<String>,
    /// 有效期天数；None = 永久或未知
    pub expire_days: Option<i64>,
    /// 提取码
    pub password: Option<String>,
}

fn share_session<T: serde::de::DeserializeOwned>(session: &str) -> Result<T> {
    serde_json::from_str(session).map_err(|_| AppError::Invalid("分享会话无效，请重新解析链接".into()))
}

pub enum UploadProgress {
    /// 秒传前计算校验值，参数是已读取的字节数
    Hashing(u64),
    /// 已上传的字节数
    Uploading(u64),
}

/// 上传时由传输队列提供的上下文
pub struct UploadCtx {
    /// 上次中断时驱动交出的续传信息，格式由驱动自定
    pub resume: Option<Value>,
    pub progress: Arc<dyn Fn(UploadProgress) + Send + Sync>,
    /// 驱动建立上传会话后调用，传输队列会把续传信息保存下来
    pub checkpoint: Arc<dyn Fn(Option<Value>) + Send + Sync>,
    pub cancel: CancellationToken,
}

/// 统一网盘接口，每个账号一个实例，内部自行处理 token 刷新。
#[async_trait]
pub trait Drive: Send + Sync {
    /// 下载单个文件时最多同时开几个连接；不限制时返回 usize::MAX，由设置决定
    fn max_connections(&self) -> usize {
        usize::MAX
    }
    async fn quota(&self) -> Result<Quota>;
    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>>;
    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile>;
    async fn rename(&self, fid: &str, name: &str) -> Result<()>;
    /// 网盘支持回收站时移入回收站，而不是彻底删除
    async fn delete(&self, fids: &[String]) -> Result<()>;
    /// 清理为拿下载地址而转存的临时副本；支持彻底删除的驱动覆盖，避免塞满回收站
    async fn delete_temp(&self, fids: &[String]) -> Result<()> {
        self.delete(fids).await
    }
    /// 文件的下载地址，每次开始下载时重新获取（地址会过期）
    async fn download_link(&self, fid: &str) -> Result<DownloadLink>;
    /// 返回同名文件夹的 fid，不存在时新建（上传本地文件夹时用，已有的会合并）
    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String>;
    /// 上传本地文件；网盘里已有同名文件时自动改名，不覆盖
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()>;
    /// 为一个或多个文件/文件夹创建分享链接
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink>;
    /// 移动到 target_fid 目录下
    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()>;
    /// 复制到 target_fid 目录下，同名时自动改名
    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()>;
    /// 回收站里的文件，time 是删除时间
    async fn list_trash(&self) -> Result<Vec<DriveFile>>;
    /// 从回收站恢复到原位置
    async fn restore(&self, fids: &[String]) -> Result<()>;
    /// 从回收站彻底删除，无法找回
    async fn delete_forever(&self, fids: &[String]) -> Result<()>;
    async fn empty_trash(&self) -> Result<()>;
    /// 按文件名搜索整个网盘，最多返回 SEARCH_LIMIT 条；不支持的网盘由前端退回到只过滤当前目录
    async fn search(&self, _keyword: &str) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("该网盘的全盘搜索"))
    }
    /// 打开别人的分享链接；password 为 None 表示不带提取码
    async fn open_share(&self, _share_id: &str, _password: Option<&str>) -> Result<OpenedShare> {
        Err(AppError::Unsupported("该网盘的分享链接解析"))
    }
    /// dir 是 open_share 返回的 root，或 list_share 返回的文件夹 fid
    async fn list_share(&self, _session: &str, _dir: &str) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("该网盘的分享链接解析"))
    }
    /// 把分享里的文件保存到自己网盘的 target_fid 目录下
    async fn save_share(&self, _session: &str, _fids: &[String], _target_fid: &str) -> Result<()> {
        Err(AppError::Unsupported("该网盘的分享链接解析"))
    }
    /// 我创建的分享列表（分享中心聚合用）；不支持的网盘返回 Unsupported
    async fn list_my_shares(&self) -> Result<Vec<ShareRecord>> {
        Err(AppError::Unsupported("该网盘暂不支持分享管理"))
    }
    /// 取消（删除）我创建的分享；ids 来自 list_my_shares 的 share_id
    async fn cancel_shares(&self, _share_ids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("该网盘暂不支持分享管理"))
    }
    /// 分享里某个文件的下载地址，每次开始下载时重新获取
    async fn share_download_link(&self, _session: &str, _fid: &str) -> Result<ShareDownload> {
        Err(AppError::Unsupported("该网盘的分享文件下载"))
    }
}

/// cleanup 是为了拿到下载地址而转存到自己网盘的临时副本（fid），下载结束后由传输队列删除
pub struct ShareDownload {
    pub link: DownloadLink,
    pub cleanup: Option<String>,
}

/// 用凭据登录并返回驱动实例；凭据有更新（如 token 轮换）时驱动会自行写回凭据存储。
pub async fn connect(
    http: Client,
    kind: DriveKind,
    account_id: String,
    credentials: Credentials,
) -> Result<Arc<dyn Drive>> {
    match kind {
        DriveKind::Alipan => Ok(Arc::new(alipan::Alipan::login(http, account_id, credentials).await?)),
        DriveKind::Baidu => Ok(Arc::new(baidu::Baidu::login(http, account_id, &credentials).await?)),
        DriveKind::Quark => Ok(Arc::new(quark::Quark::login(http, &credentials, &quark::QUARK)?)),
        DriveKind::Uc => Ok(Arc::new(quark::Quark::login(http, &credentials, &quark::UC)?)),
        DriveKind::Pan115 => Ok(Arc::new(pan115::Pan115::login(http, &credentials).await?)),
        DriveKind::Pan123 => Ok(Arc::new(pan123::Pan123::login(http, &credentials).await?)),
        DriveKind::Lanzou => Ok(Arc::new(lanzou::Lanzou::login(http, &credentials).await?)),
        DriveKind::LanzouClassic => Ok(Arc::new(lanzou_pc::LanzouPc::login(&credentials).await?)),
        DriveKind::Xunlei => Ok(Arc::new(xunlei::Xunlei::login(http, account_id, &credentials).await?)),
        DriveKind::C139 => Ok(Arc::new(c139::C139::login(http, &credentials).await?)),
        DriveKind::Guangya => Ok(Arc::new(guangya::GuangYa::login(http, account_id, &credentials).await?)),
        DriveKind::Tianyi => Ok(Arc::new(tianyi::Tianyi::login(http, &credentials).await?)),
        DriveKind::Onedrive => Ok(Arc::new(onedrive::OneDrive::login(http, account_id, &credentials).await?)),
        DriveKind::Dropbox => Ok(Arc::new(dropbox::Dropbox::login(http, account_id, &credentials).await?)),
        DriveKind::BaiduOpen => {
            Ok(Arc::new(baidu_open::BaiduOpen::login(http, account_id, &credentials).await?))
        }
        DriveKind::Box => Ok(Arc::new(box_drive::BoxDrive::login(http, account_id, &credentials).await?)),
        DriveKind::Gdrive => Ok(Arc::new(google::GoogleDrive::login(http, account_id, &credentials).await?)),
        DriveKind::Webdav => Ok(Arc::new(webdav::WebDav::login(http, &credentials).await?)),
        DriveKind::Local => Err(AppError::Unsupported(kind.label())),
    }
}

pub const TIME_FORMAT: &str = "%Y-%m-%d %H:%M";

fn format_time(rfc3339: &str) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(rfc3339).ok()?;
    Some(time.with_timezone(&Local).format(TIME_FORMAT).to_string())
}

/// Unix 时间戳（秒）
/// 秒和毫秒都接受：夸克/UC 的 updated_at、delete_at 是 13 位毫秒。
/// 超过 1e11 的按毫秒算（秒级时间戳要到公元 5000 年后才会这么大）
fn format_unix(secs: i64) -> Option<String> {
    let secs = if secs > 100_000_000_000 { secs / 1000 } else { secs };
    let time = DateTime::from_timestamp(secs, 0)?;
    Some(time.with_timezone(&Local).format(TIME_FORMAT).to_string())
}

fn now_time() -> String {
    Local::now().format(TIME_FORMAT).to_string()
}

/// ensure_folder 的公共实现：父目录里已有同名文件夹就复用，没有才新建。
/// 直接新建的话，重传同一个文件夹时有的网盘报同名冲突、有的自动改名成「照片(1)」
pub async fn ensure_folder_by_list<D: Drive + ?Sized>(drive: &D, parent_fid: &str, name: &str) -> Result<String> {
    let files = drive.list(parent_fid).await?;
    if let Some(folder) = files.into_iter().find(|f| f.is_dir && f.name == name) {
        return Ok(folder.fid);
    }
    Ok(drive.create_folder(parent_fid, name).await?.fid)
}

/// 列表翻页默认最多读这么多页（每页 100~200 项，够十万级文件）
pub const MAX_LIST_PAGES: usize = 1000;

/// 全盘搜索最多返回的条数；搜索是为了找到文件，结果太多说明关键词该换了
pub const SEARCH_LIMIT: usize = 100;

/// 翻页保护：到了页数上限或游标原地不动就报错。
/// 悄悄停下会让列表少文件、文件夹下载漏文件；不停下又可能永远翻不完
pub struct Pager {
    page: usize,
    max: usize,
    last: Option<String>,
}

impl Pager {
    pub fn new() -> Self {
        Self::with_max(MAX_LIST_PAGES)
    }

    pub fn with_max(max: usize) -> Self {
        Self { page: 1, max, last: None }
    }

    /// 准备去读下一页（游标 / 偏移是 next）时调用
    pub fn advance(&mut self, next: &str) -> Result<()> {
        if self.last.as_deref() == Some(next) {
            return Err(AppError::Api("网盘返回的翻页位置没有前进，已停止读取，请刷新重试".into()));
        }
        self.page += 1;
        if self.page > self.max {
            return Err(too_many_pages(self.max));
        }
        self.last = Some(next.to_owned());
        Ok(())
    }
}

pub fn too_many_pages(max: usize) -> AppError {
    AppError::Api(format!("这个目录的内容太多（超过 {max} 页），无法完整列出"))
}

/// 按页码翻页的循环在每页开头调用（page 从 1 开始）
pub fn check_page(page: usize) -> Result<()> {
    if page > MAX_LIST_PAGES { Err(too_many_pages(MAX_LIST_PAGES)) } else { Ok(()) }
}

/// 网盘返回的下载地址只允许公网的 http/https，防止被引导去访问本机或内网服务
pub fn public_url(url: &str) -> Result<()> {
    let invalid = || AppError::Api("网盘返回的下载地址无效".into());
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(invalid());
    }
    if !is_public_host(&parsed) {
        return Err(AppError::Api("网盘返回的下载地址指向本机或内网，已拒绝".into()));
    }
    Ok(())
}

/// 网盘接口的数字和 ID 字段经常在数字、字符串之间换来换去（同一个接口不同版本也会变），
/// 这几个反序列化函数两种都接受；null、空串、解析不了的按缺省值处理，不让整页解析失败
pub mod lenient {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    fn as_u64(v: &Value) -> Option<u64> {
        match v {
            Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn as_i64(v: &Value) -> Option<i64> {
        match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn as_id(v: &Value) -> Option<String> {
        match v {
            Value::Number(n) => Some(n.to_string()),
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        }
    }

    pub fn u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        Ok(as_u64(&Value::deserialize(d)?).unwrap_or(0))
    }

    pub fn opt_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        Ok(as_u64(&Value::deserialize(d)?))
    }

    pub fn i64<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        Ok(as_i64(&Value::deserialize(d)?).unwrap_or(0))
    }

    /// ID：数字转成十进制字符串
    pub fn id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(as_id(&Value::deserialize(d)?).unwrap_or_default())
    }

    pub fn opt_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        Ok(as_id(&Value::deserialize(d)?))
    }

    pub fn opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        Ok(match Value::deserialize(d)? {
            Value::String(s) if !s.is_empty() => Some(s),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    }

    /// String：null / 缺失 / 其他类型 → 空串（部分网盘对同一字段时而给值时而给 null）
    pub fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(match Value::deserialize(d)? {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
    }
}

/// 下载和预览客户端的重定向策略：最多 10 跳；从公网地址出发时每一跳都必须仍是公网地址。
/// 起点本来就是内网的（用户自己配的局域网 WebDAV）不拦，否则 NAS 的内部跳转会失败。
/// 跨主机跳转时 reqwest 会自己去掉 Authorization / Cookie，不会把网盘凭据带过去
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("重定向次数过多");
        }
        let started_public = attempt.previous().first().is_none_or(is_public_host);
        let next_ok = matches!(attempt.url().scheme(), "http" | "https") && is_public_host(attempt.url());
        if started_public && !next_ok {
            return attempt.error("下载地址被重定向到本机或内网，已拒绝");
        }
        attempt.follow()
    })
}

/// 主机名不是 localhost，IP 字面量不是本机、内网或保留地址；域名的解析结果需另行检查
pub fn is_public_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    // IPv6 字面量在 host_str 里带方括号
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => is_public_ip(ip),
        Err(_) => host != "localhost" && !host.ends_with(".localhost"),
    }
}

pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    let v4_blocked = |ip: Ipv4Addr| {
        let [a, b, c, _] = ip.octets();
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_broadcast()
            || ip.is_multicast()
            || a == 0
            // 100.64.0.0/10 运营商级 NAT
            || (a == 100 && (b & 0xc0) == 64)
            // 192.0.0.0/24 协议分配，192.0.2.0/24、198.51.100.0/24、203.0.113.0/24 文档示例
            || (a == 192 && b == 0 && (c == 0 || c == 2))
            || (a == 198 && b == 51 && c == 100)
            || (a == 203 && b == 0 && c == 113)
            // 198.18.0.0/15 基准测试，240.0.0.0/4 保留
            || (a == 198 && (b & 0xfe) == 18)
            || a >= 240
    };
    match ip {
        IpAddr::V4(ip) => !v4_blocked(ip),
        IpAddr::V6(ip) => {
            let s = ip.segments();
            // 内嵌 IPv4 的几种写法，按里面的 IPv4 判断
            let embedded = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
            let blocked = ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                // 2001:db8::/32 文档示例
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || ip.to_ipv4_mapped().is_some_and(v4_blocked)
                // ::a.b.c.d（已废弃的 IPv4 兼容地址）
                || (s[..6].iter().all(|&x| x == 0) && v4_blocked(embedded(s[6], s[7])))
                // 64:ff9b::/96 NAT64
                || (s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && v4_blocked(embedded(s[6], s[7])))
                // 2002::/16 6to4
                || (s[0] == 0x2002 && v4_blocked(embedded(s[1], s[2])));
            !blocked
        }
    }
}

/// 只解析到公网地址的 DNS：域名本身看不出指向哪里（如 127.0.0.1.nip.io），
/// 下载、预览连接前过滤掉解析结果里的本机、内网地址；全被过滤掉就拒绝连接。
/// 用户自己填的 WebDAV 地址允许内网，那个 Client 不用它
pub struct PublicDnsResolver;

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            // 端口由连接器按 URL 改写，这里随便给一个
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| is_public_ip(addr.ip()))
                .collect();
            if addrs.is_empty() {
                let message = format!("{host} 解析到的是本机或内网地址，已拒绝连接");
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(message));
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// 失败响应的说明：网盘通常返回带错误信息的 JSON，取不到时只给状态码
pub fn describe_failure(status: reqwest::StatusCode, body: &str) -> String {
    let detail = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| {
        ["error_msg", "message", "errmsg", "msg"]
            .iter()
            .find_map(|key| v.get(*key).and_then(|m| m.as_str()).filter(|m| !m.is_empty()).map(str::to_owned))
    });
    match detail {
        Some(detail) => format!("HTTP {status}：{detail}"),
        None => format!("HTTP {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_urls() {
        assert!(public_url("https://d.pcs.baidu.com/file/abc?x=1").is_ok());
        assert!(public_url("http://1.2.3.4/a").is_ok());
        for bad in [
            "ftp://example.com/a",
            "http://localhost/a",
            "http://127.0.0.1/a",
            "http://192.168.1.2/a",
            "http://10.0.0.1/a",
            "http://169.254.1.1/a",
            "http://[::1]/a",
            "http://[::ffff:127.0.0.1]/a",
            "file:///C:/a",
            "not a url",
        ] {
            assert!(public_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn failure_text() {
        let status = reqwest::StatusCode::FORBIDDEN;
        let body = r#"{"error_code":31326,"error_msg":"user is not authorized"}"#;
        assert_eq!(describe_failure(status, body), "HTTP 403 Forbidden：user is not authorized");
        assert_eq!(describe_failure(status, "<html></html>"), "HTTP 403 Forbidden");
    }
}
