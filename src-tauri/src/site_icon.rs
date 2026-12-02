//! 网盘图标：抓取官网首页，收集 `<link rel="icon">`、`apple-touch-icon`、Web App Manifest
//! 里声明的图标，以及 `/apple-touch-icon.png`、`/favicon.ico` 等约定路径，全部下载后按
//! 实际像素尺寸挑最大的一张（SVG 是矢量，直接优先）。ICO 里内嵌了 PNG 的，取出其中最大的一帧。
//! 结果转成 data URL 缓存在应用数据目录，7 天后重新获取，刷新失败时继续用旧的。
//!
//! 页面声明的图标地址可以指向任意主机，所以不让 reqwest 自动跳转：每一跳都先校验协议、
//! 主机字面量和 DNS 解析结果，拒绝本机、内网和保留地址。

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use futures_util::{future, StreamExt};
use reqwest::{header, redirect, Client, Url};
use serde::Deserialize;

use crate::drive::{self, DriveKind};
use crate::error::{AppError, Result};

const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// 缓存格式版本；选图规则变化时递增，让旧的低清缓存失效
const CACHE_VERSION: u32 = 2;
/// 图标声明都在 `<head>` 里，首页只读开头这些
const MAX_HTML: usize = 512 * 1024;
const MAX_MANIFEST: usize = 256 * 1024;
const MAX_ICON: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// 同时下载的候选图标上限
const MAX_CANDIDATES: usize = 10;
/// SVG 是矢量，按这个尺寸参与比较
const VECTOR_SIZE: u32 = 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 各网盘官网首页；本地磁盘和 WebDAV（服务器各不相同）没有图标可取
fn homepage(kind: DriveKind) -> Option<&'static str> {
    Some(match kind {
        DriveKind::Alipan => "https://www.alipan.com/",
        DriveKind::Baidu => "https://pan.baidu.com/",
        DriveKind::Pan115 => "https://115.com/",
        DriveKind::Pan123 => "https://www.123pan.com/",
        DriveKind::Quark => "https://pan.quark.cn/",
        DriveKind::Uc => "https://drive.uc.cn/",
        DriveKind::Lanzou => "https://www.ilanzou.com/",
        DriveKind::LanzouClassic => "https://www.lanzou.com/",
        DriveKind::Xunlei => "https://pan.xunlei.com/",
        DriveKind::C139 => "https://yun.139.com/",
        DriveKind::Guangya => "https://www.guangyapan.com/",
        DriveKind::Tianyi => "https://cloud.189.cn/",
        DriveKind::Onedrive => "https://onedrive.live.com/",
        DriveKind::Dropbox => "https://www.dropbox.com/",
        DriveKind::BaiduOpen => "https://pan.baidu.com/",
        DriveKind::Box => "https://www.box.com/",
        DriveKind::Gdrive => "https://drive.google.com/",
        DriveKind::Webdav | DriveKind::Local => return None,
    })
}

pub struct SiteIcons {
    http: Client,
    dir: PathBuf,
}

impl SiteIcons {
    pub fn new(data_dir: &Path) -> Result<Self> {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::ACCEPT, header::HeaderValue::from_static("text/html,image/*,*/*;q=0.8"));
        headers.insert(header::ACCEPT_LANGUAGE, header::HeaderValue::from_static("zh-CN,zh;q=0.9"));
        let http = Client::builder()
            // 跳转由 get_limited 逐跳校验后手动跟随；DNS 解析也过滤内网地址，
            // 关掉 ensure_public 校验与实际连接之间的 rebinding TOCTOU
            .dns_resolver(std::sync::Arc::new(crate::drive::PublicDnsResolver))
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15))
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .build()?;
        Ok(Self { http, dir: data_dir.join("icons") })
    }

    /// 返回 `data:image/...;base64,...`，前端直接放进 `<img src>`
    pub async fn get(&self, kind: DriveKind) -> Result<String> {
        let home = homepage(kind).ok_or(AppError::Unsupported("该网盘的图标"))?;
        let name = kind.as_str();
        let path = self.dir.join(format!("{name}.v{CACHE_VERSION}.txt"));
        let cached = tokio::fs::read_to_string(&path).await.ok().filter(|s| s.starts_with("data:image/"));
        let fresh = is_fresh(&path).await;
        if let Some(url) = cached.as_ref().filter(|_| fresh) {
            return Ok(url.clone());
        }
        match self.fetch(home).await {
            Ok(data_url) => {
                if let Err(e) = save(&self.dir, &path, &data_url).await {
                    eprintln!("[allpan] 缓存网盘图标失败：{e}");
                }
                // 旧版本的缓存文件不再使用
                let _ = tokio::fs::remove_file(self.dir.join(format!("{name}.txt"))).await;
                Ok(data_url)
            }
            Err(e) => cached.ok_or(e),
        }
    }

    async fn fetch(&self, home: &str) -> Result<String> {
        let home = Url::parse(home).map_err(|e| AppError::Internal(e.to_string()))?;
        let mut candidates = Vec::new();
        // 首页可能跳到别的域名，相对地址按最终地址解析
        let mut origin = home.clone();
        match self.get_limited(home.clone(), MAX_HTML, true).await {
            Ok((url, html)) => {
                let head = parse_head(&String::from_utf8_lossy(&html), &url);
                candidates = head.icons;
                if let Some(manifest) = head.manifest {
                    match self.manifest_icons(manifest).await {
                        Ok(icons) => candidates.extend(icons),
                        Err(e) => eprintln!("[allpan] 读取 {url} 的 manifest 失败：{e}"),
                    }
                }
                origin = url;
            }
            Err(e) => eprintln!("[allpan] 打开 {home} 失败，改用约定的图标路径：{e}"),
        }
        // 很多站点不在页面里声明，但在这些约定路径上提供了图标
        for base in [&origin, &home] {
            for (path, score) in [("/apple-touch-icon.png", 180), ("/apple-touch-icon-precomposed.png", 180), ("/favicon.ico", 16)] {
                if let Ok(url) = base.join(path) {
                    candidates.push(Candidate { url, score, maskable: false });
                }
            }
        }
        let mut seen = HashSet::new();
        candidates.retain(|c| seen.insert(c.url.to_string()));
        candidates.sort_by_key(|c| Reverse(c.score));
        candidates.truncate(MAX_CANDIDATES);

        // 声明的尺寸经常不准，全部下载下来按实际像素比较；同样大时保留声明优先级高的
        let results = future::join_all(candidates.iter().map(|c| self.download_icon(c))).await;
        let mut best: Option<Icon> = None;
        let mut last_err = None;
        for result in results {
            match result {
                Ok(icon) if best.as_ref().is_none_or(|b| icon.size > b.size) => best = Some(icon),
                Ok(_) => {}
                Err(e) => last_err = Some(e),
            }
        }
        let icon = best.ok_or_else(|| last_err.unwrap_or_else(|| AppError::Api("没有找到网站图标".into())))?;
        Ok(format!("data:{};base64,{}", icon.mime, base64::engine::general_purpose::STANDARD.encode(&icon.bytes)))
    }

    async fn manifest_icons(&self, url: Url) -> Result<Vec<Candidate>> {
        let (url, body) = self.get_limited(url, MAX_MANIFEST, false).await?;
        Ok(parse_manifest(&body, &url))
    }

    async fn download_icon(&self, c: &Candidate) -> Result<Icon> {
        let bytes = if c.url.scheme() == "data" {
            decode_data_url(c.url.as_str())?
        } else {
            self.get_limited(c.url.clone(), MAX_ICON, false).await?.1
        };
        // 按文件内容判断格式，不信任服务器给的 Content-Type
        let mime = sniff_image(&bytes).ok_or_else(|| AppError::Api(format!("{} 不是有效的图片", c.url)))?;
        let mut icon = match mime {
            "image/svg+xml" => Icon { mime, bytes, size: VECTOR_SIZE },
            "image/x-icon" => largest_ico_frame(bytes)?,
            _ => {
                let (w, h) =
                    raster_size(mime, &bytes).ok_or_else(|| AppError::Api(format!("{} 的图片尺寸无法识别", c.url)))?;
                // 按短边算，横幅式的长条 logo 缩进方块里会很小
                Icon { mime, bytes, size: w.min(h) }
            }
        };
        if c.maskable {
            // maskable 图标四周留有大块安全区，实际 logo 只占中间一部分
            icon.size /= 2;
        }
        Ok(icon)
    }

    /// GET 并读取最多 `limit` 字节；`truncate` 为 false 时超出即报错
    async fn get_limited(&self, mut url: Url, limit: usize, truncate: bool) -> Result<(Url, Vec<u8>)> {
        for _ in 0..=MAX_REDIRECTS {
            ensure_public(&url).await?;
            let resp = self.http.get(url.clone()).send().await?;
            let status = resp.status();
            if status.is_redirection() {
                url = resp
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|loc| url.join(loc).ok())
                    .ok_or_else(|| AppError::Api("网站返回了无效的跳转".into()))?;
                continue;
            }
            if !status.is_success() {
                return Err(AppError::Api(format!("{url} 返回 HTTP {}", status.as_u16())));
            }
            if !truncate && resp.content_length().is_some_and(|n| n > limit as u64) {
                return Err(AppError::Api(format!("{url} 文件过大")));
            }
            let mut body = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                let room = limit - body.len();
                if chunk.len() > room {
                    if !truncate {
                        return Err(AppError::Api(format!("{url} 文件过大")));
                    }
                    body.extend_from_slice(&chunk[..room]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            return Ok((url, body));
        }
        Err(AppError::Api("网站跳转次数过多".into()))
    }
}

async fn is_fresh(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < CACHE_TTL)
}

async fn save(dir: &Path, path: &Path, data_url: &str) -> Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::write(path, data_url).await?;
    Ok(())
}

/// 只允许 http/https，主机不能是本机、内网或保留地址，域名解析结果也要满足
async fn ensure_public(url: &Url) -> Result<()> {
    let rejected = || AppError::Invalid(format!("图标地址 {url} 指向本机或内网，已拒绝"));
    if !matches!(url.scheme(), "http" | "https") || !drive::is_public_host(url) {
        return Err(rejected());
    }
    if let Some(domain) = url.domain() {
        let port = url.port_or_known_default().unwrap_or(443);
        let mut addrs = tokio::net::lookup_host((domain, port))
            .await
            .map_err(|e| AppError::Api(format!("解析 {domain} 失败：{e}")))?;
        if addrs.any(|addr| !drive::is_public_ip(addr.ip())) {
            return Err(rejected());
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Candidate {
    url: Url,
    /// 下载前的优先级：声明的像素尺寸，SVG 视为 VECTOR_SIZE
    score: u32,
    /// manifest 里只声明了 purpose=maskable
    maskable: bool,
}

struct Icon {
    mime: &'static str,
    bytes: Vec<u8>,
    /// 实际像素（短边）
    size: u32,
}

#[derive(Debug, Default)]
struct Head {
    icons: Vec<Candidate>,
    manifest: Option<Url>,
}

/// 从首页 `<head>` 的 `<link>` 标签里找图标和 manifest，图标按声明的清晰度从高到低排序
fn parse_head(html: &str, base: &Url) -> Head {
    // ASCII 小写不改变字节位置，可以用它定位、再回原文取值
    let lower = html.to_ascii_lowercase();
    let end = lower.find("</head>").unwrap_or(lower.len());
    let mut head = Head::default();
    let mut pos = 0;
    while pos < end {
        let Some(i) = lower[pos..end].find("<link") else { break };
        let start = pos + i + "<link".len();
        let Some(close) = lower[start..].find('>') else { break };
        pos = start + close;
        let attrs = parse_attrs(&html[start..pos]);

        let rel = attr(&attrs, "rel").unwrap_or_default().to_ascii_lowercase();
        let rels: Vec<&str> = rel.split_ascii_whitespace().collect();
        let manifest = rels.contains(&"manifest");
        let apple = rels.iter().any(|r| r.starts_with("apple-touch-icon"));
        // mask-icon 是 Safari 的单色剪影，没有品牌色
        if !manifest && ((!apple && !rels.contains(&"icon")) || rels.contains(&"mask-icon")) {
            continue;
        }
        let Some(href) = attr(&attrs, "href").filter(|h| !h.trim().is_empty()) else { continue };
        let Ok(url) = base.join(&decode_entities(href.trim())) else { continue };

        if manifest {
            if head.manifest.is_none() && matches!(url.scheme(), "http" | "https") {
                head.manifest = Some(url);
            }
            continue;
        }
        if !matches!(url.scheme(), "http" | "https" | "data") {
            continue;
        }
        // 没写尺寸时：apple-touch-icon 通常 180，.ico 多半只有 16，其他按 32
        let fallback = if apple {
            180
        } else if url.path().ends_with(".ico") {
            16
        } else {
            32
        };
        let sizes = attr(&attrs, "sizes").unwrap_or_default();
        let mime = attr(&attrs, "type").unwrap_or_default();
        let score = hint_score(sizes, mime, &url, fallback);
        head.icons.push(Candidate { url, score, maskable: false });
    }
    head.icons.sort_by_key(|c| Reverse(c.score));
    head
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    icons: Vec<ManifestIcon>,
}

#[derive(Deserialize)]
struct ManifestIcon {
    src: String,
    #[serde(default)]
    sizes: String,
    #[serde(default, rename = "type")]
    mime: String,
    #[serde(default)]
    purpose: String,
}

/// Web App Manifest 的 icons，通常有 192、512 这样的大图
fn parse_manifest(body: &[u8], base: &Url) -> Vec<Candidate> {
    let Ok(manifest) = serde_json::from_slice::<Manifest>(body) else { return Vec::new() };
    manifest
        .icons
        .into_iter()
        .filter_map(|icon| {
            let purpose = icon.purpose.to_ascii_lowercase();
            let purposes: Vec<&str> = purpose.split_ascii_whitespace().collect();
            let any = purposes.is_empty() || purposes.contains(&"any");
            let maskable = !any && purposes.contains(&"maskable");
            // 只有 monochrome 的是单色剪影
            if !any && !maskable {
                return None;
            }
            let url = base.join(icon.src.trim()).ok()?;
            if !matches!(url.scheme(), "http" | "https" | "data") {
                return None;
            }
            let score = hint_score(&icon.sizes, &icon.mime, &url, 192);
            Some(Candidate { url, score: if maskable { score / 2 } else { score }, maskable })
        })
        .collect()
}

fn hint_score(sizes: &str, mime: &str, url: &Url, fallback: u32) -> u32 {
    let svg = sizes.eq_ignore_ascii_case("any")
        || mime.contains("svg")
        || url.path().ends_with(".svg")
        || url.as_str().starts_with("data:image/svg");
    if svg {
        return VECTOR_SIZE;
    }
    sizes
        .split_ascii_whitespace()
        .filter_map(|s| s.split(['x', 'X']).next()?.parse::<u32>().ok())
        .max()
        .unwrap_or(fallback)
}

/// 解析标签内的属性，名称转小写；支持双引号、单引号和不带引号的值
fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() || b[i] == b'/' {
            i += 1;
            continue;
        }
        let name_start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' {
            i += 1;
        }
        let name = s[name_start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let quote = b[i];
                i += 1;
                let value_start = i;
                while i < b.len() && b[i] != quote {
                    i += 1;
                }
                value = s[value_start..i].to_string();
                i += 1;
            } else {
                let value_start = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = s[value_start..i].to_string();
            }
        }
        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&").replace("&#38;", "&").replace("&quot;", "\"").replace("&#39;", "'")
}

fn decode_data_url(url: &str) -> Result<Vec<u8>> {
    let invalid = || AppError::Api("内嵌图标格式无效".into());
    let (meta, data) = url.strip_prefix("data:").and_then(|s| s.split_once(',')).ok_or_else(invalid)?;
    let bytes = if meta.ends_with(";base64") {
        base64::engine::general_purpose::STANDARD.decode(data.trim()).map_err(|_| invalid())?
    } else {
        percent_encoding::percent_decode_str(data).collect()
    };
    if bytes.len() > MAX_ICON {
        return Err(AppError::Api("图标文件过大".into()));
    }
    Ok(bytes)
}

fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(PNG_SIGNATURE) {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF8") {
        Some("image/gif")
    } else if b.starts_with(&[0, 0, 1, 0]) {
        Some("image/x-icon")
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        let head = String::from_utf8_lossy(&b[..b.len().min(4096)]).to_ascii_lowercase();
        head.contains("<svg").then_some("image/svg+xml")
    }
}

/// ICO 目录里挑最大的一帧：内嵌 PNG 的直接取出这张 PNG；
/// 最大的是 BMP 帧时保留整个 ICO，浏览器显示其中最大的一帧
fn largest_ico_frame(bytes: Vec<u8>) -> Result<Icon> {
    let invalid = || AppError::Api("ICO 图标格式无效".into());
    let count = usize::from(le16(&bytes, 4).ok_or_else(invalid)?);
    let dim = |b: u8| if b == 0 { 256 } else { u32::from(b) };
    // (尺寸, 偏移, 长度)
    let mut best: Option<(u32, usize, usize)> = None;
    for i in 0..count {
        let Some(entry) = bytes.get(6 + i * 16..6 + i * 16 + 16) else { break };
        let (Some(len), Some(offset)) = (le32(entry, 8), le32(entry, 12)) else { continue };
        let (len, offset) = (len as usize, offset as usize);
        let Some(data) = offset.checked_add(len).and_then(|end| bytes.get(offset..end)) else { continue };
        // PNG 帧以它自己的文件头为准，目录里的宽高最多只能记到 256
        let size = match png_size(data) {
            Some((w, h)) => w.min(h),
            None => dim(entry[0]).min(dim(entry[1])),
        };
        if best.is_none_or(|(s, ..)| size > s) {
            best = Some((size, offset, len));
        }
    }
    let (size, offset, len) = best.ok_or_else(invalid)?;
    let frame = &bytes[offset..offset + len];
    if frame.starts_with(PNG_SIGNATURE) {
        Ok(Icon { mime: "image/png", bytes: frame.to_vec(), size })
    } else {
        Ok(Icon { mime: "image/x-icon", bytes, size })
    }
}

/// 位图的宽高，只读文件头
fn raster_size(mime: &str, b: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" => png_size(b),
        "image/gif" => Some((u32::from(le16(b, 6)?), u32::from(le16(b, 8)?))),
        "image/jpeg" => jpeg_size(b),
        "image/webp" => webp_size(b),
        _ => None,
    }
}

fn png_size(b: &[u8]) -> Option<(u32, u32)> {
    if !b.starts_with(PNG_SIGNATURE) || b.get(12..16)? != b"IHDR" {
        return None;
    }
    Some((be32(b, 16)?, be32(b, 20)?))
}

/// 找第一个 SOF 段（C0–CF，除去 C4 DHT、C8、CC DAC）
fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    while i + 9 < b.len() {
        if b[i] != 0xff {
            return None;
        }
        let marker = b[i + 1];
        match marker {
            // 填充字节
            0xff => i += 1,
            // 没有长度字段的标记
            0x01 | 0xd0..=0xd8 => i += 2,
            // 图像数据开始或结束前还没遇到 SOF
            0xd9 | 0xda => return None,
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                let h = be16(b, i + 5)?;
                let w = be16(b, i + 7)?;
                return Some((u32::from(w), u32::from(h)));
            }
            _ => i += 2 + usize::from(be16(b, i + 2)?),
        }
    }
    None
}

fn webp_size(b: &[u8]) -> Option<(u32, u32)> {
    match b.get(12..16)? {
        b"VP8X" => Some((le24(b, 24)? + 1, le24(b, 27)? + 1)),
        b"VP8L" => {
            let bits = le32(b, 21)?;
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8 " => Some((u32::from(le16(b, 26)? & 0x3fff), u32::from(le16(b, 28)? & 0x3fff))),
        _ => None,
    }
}

fn le16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn le24(b: &[u8], i: usize) -> Option<u32> {
    let s = b.get(i..i + 3)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], 0]))
}

fn le32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v
    }

    fn ico(frames: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = vec![0, 0, 1, 0];
        out.extend_from_slice(&(frames.len() as u16).to_le_bytes());
        let mut offset = 6 + frames.len() * 16;
        for (dim, data) in frames {
            out.extend_from_slice(&[*dim, *dim, 0, 0, 1, 0, 32, 0]);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += data.len();
        }
        for (_, data) in frames {
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn picks_largest_declared_icon() {
        let base = Url::parse("https://pan.example.com/home/").unwrap();
        let html = r#"<html><head>
            <link rel="shortcut icon" href="/favicon.ico">
            <LINK REL='apple-touch-icon' sizes="152x152" href=touch.png />
            <link rel="icon" type="image/png" sizes="16x16 32x32" href="//cdn.example.com/i.png?a=1&amp;b=2">
            <link rel="mask-icon" href="/mask.svg">
            <link rel="manifest" href="/site.webmanifest">
            <link rel="stylesheet" href="/a.css">
        </head><body><link rel="icon" href="/late.png"></body></html>"#;
        let head = parse_head(html, &base);
        let urls: Vec<String> = head.icons.into_iter().map(|c| c.url.to_string()).collect();
        assert_eq!(
            urls,
            [
                "https://pan.example.com/home/touch.png",
                "https://cdn.example.com/i.png?a=1&b=2",
                "https://pan.example.com/favicon.ico",
            ]
        );
        assert_eq!(head.manifest.unwrap().as_str(), "https://pan.example.com/site.webmanifest");
    }

    #[test]
    fn svg_icon_ranks_first() {
        let base = Url::parse("https://a.example.com/").unwrap();
        let html = r#"<head><link rel="icon" href="/a.png" sizes="192x192"><link rel="icon" href="/a.svg"></head>"#;
        assert_eq!(parse_head(html, &base).icons[0].url.path(), "/a.svg");
    }

    #[test]
    fn reads_manifest_icons() {
        let base = Url::parse("https://a.example.com/static/app.webmanifest").unwrap();
        let body = br#"{"icons":[
            {"src":"icon-192.png","sizes":"192x192","type":"image/png"},
            {"src":"/mask-512.png","sizes":"512x512","purpose":"maskable"},
            {"src":"mono.png","sizes":"512x512","purpose":"monochrome"}
        ]}"#;
        let icons = parse_manifest(body, &base);
        assert_eq!(icons.len(), 2);
        assert_eq!(icons[0].url.as_str(), "https://a.example.com/static/icon-192.png");
        assert_eq!((icons[0].score, icons[0].maskable), (192, false));
        assert_eq!((icons[1].score, icons[1].maskable), (256, true));
        assert!(parse_manifest(b"not json", &base).is_empty());
    }

    #[test]
    fn parses_attributes() {
        let attrs = parse_attrs(r#" rel = "icon" href='/a b.png' sizes=32x32 crossorigin /"#);
        assert_eq!(attr(&attrs, "rel"), Some("icon"));
        assert_eq!(attr(&attrs, "href"), Some("/a b.png"));
        assert_eq!(attr(&attrs, "sizes"), Some("32x32"));
        assert_eq!(attr(&attrs, "crossorigin"), Some(""));
    }

    #[test]
    fn sniffs_formats() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff_image(&[0, 0, 1, 0, 1, 0]), Some("image/x-icon"));
        assert_eq!(sniff_image(b"<?xml version=\"1.0\"?><svg></svg>"), Some("image/svg+xml"));
        assert_eq!(sniff_image(b"<!doctype html><html>"), None);
    }

    #[test]
    fn reads_raster_sizes() {
        assert_eq!(raster_size("image/png", &png_header(180, 120)), Some((180, 120)));
        assert_eq!(raster_size("image/gif", b"GIF89a\x20\x00\x10\x00"), Some((32, 16)));

        let mut jpg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x4a, 0x46];
        jpg.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x20, 0x00, 0x40, 0x03, 0, 0, 0]);
        assert_eq!(raster_size("image/jpeg", &jpg), Some((64, 32)));

        let mut webp = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        webp.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 199, 0, 0, 99, 0, 0]);
        assert_eq!(raster_size("image/webp", &webp), Some((200, 100)));
    }

    #[test]
    fn extracts_largest_png_frame_from_ico() {
        let png = png_header(256, 256);
        let bmp = [0u8; 40];
        let icon = largest_ico_frame(ico(&[(16, &bmp), (0, &png)])).unwrap();
        assert_eq!((icon.mime, icon.size), ("image/png", 256));
        assert_eq!(icon.bytes, png);

        let only_bmp = ico(&[(16, &bmp), (48, &bmp)]);
        let icon = largest_ico_frame(only_bmp.clone()).unwrap();
        assert_eq!((icon.mime, icon.size), ("image/x-icon", 48));
        assert_eq!(icon.bytes, only_bmp);
    }

    #[test]
    fn decodes_data_urls() {
        assert_eq!(decode_data_url("data:image/svg+xml,%3Csvg%3E").unwrap(), b"<svg>");
        assert_eq!(decode_data_url("data:image/png;base64,iVBORw==").unwrap(), b"\x89PNG");
    }
}
