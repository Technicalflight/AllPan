//! 文件预览。
//!
//! 图片、音视频、PDF 通过自定义协议 `allpan://` 加载：网页里的 <img> / <video> 请求
//! `{driveId}/{fid}?ext=mp4`，这里按需取网盘下载地址（缓存一段时间），
//! 把 Range 请求转发过去。自定义协议只能整块返回响应，所以每次最多读 MAX_CHUNK，
//! 播放器会自己按段继续请求。
//! 文本文件走 preview_text 命令，只读开头 TEXT_LIMIT。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use percent_encoding::percent_decode_str;
use reqwest::Client;
use serde::Serialize;
use tauri::http::{Request, Response, StatusCode, header};
use tauri::{AppHandle, Manager, Runtime, UriSchemeContext, UriSchemeResponder};

use crate::accounts::DriveManager;
use crate::drive::DownloadLink;
use crate::error::{AppError, Result};

pub const SCHEME: &str = "allpan";
const MB: u64 = 1024 * 1024;
/// 单次响应的最大字节数
const MAX_CHUNK: u64 = 4 * MB;
/// 不带 Range 的请求（图片、PDF）整个读取，超过这个大小不预览；与前端 FULL_LIMIT 一致
const FULL_LIMIT: u64 = 64 * MB;
const TEXT_LIMIT: u64 = 512 * 1024;
/// 服务器不支持 Range 时，最多跳过这么多字节去取中间的一段；再往后就太慢了，直接报错
const RANGE_SKIP_LIMIT: u64 = 64 * MB;
/// 下载地址缓存时间，阿里云盘的地址有效期远长于此
const LINK_TTL: Duration = Duration::from_secs(30 * 60);

type LinkKey = (String, String);

pub struct Preview {
    /// 只连公网地址，网盘给的预览地址都走它
    http: Client,
    /// 不过滤内网地址，只给 WebDAV 用
    lan_http: Client,
    links: Mutex<HashMap<LinkKey, (DownloadLink, Instant)>>,
}

#[derive(Serialize)]
pub struct TextPreview {
    text: String,
    /// 文件超过 TEXT_LIMIT，只返回了开头
    truncated: bool,
}

struct Chunk {
    size: Option<u64>,
    /// 实际读取的范围（含两端）；None 表示整个文件
    range: Option<(u64, u64)>,
    body: Vec<u8>,
}

impl Preview {
    pub fn new() -> Result<Self> {
        let builder = || {
            Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(120))
                .redirect(crate::drive::redirect_policy())
        };
        // 网盘给的地址只连公网；用户自己填的 WebDAV 允许是局域网 NAS，单独一个不过滤的。
        // 国际网盘的 CDN 域名（如 Dropbox 的 dl.dropboxusercontent.com）常被墙：
        // 有代理时走代理（代理负责解析，不挂公网 DNS 过滤器——否则代理的
        // 127.0.0.1 会被当成内网地址拒绝），无代理时保持公网过滤直连
        let http = if crate::net_proxy::detect().is_some() {
            crate::net_proxy::apply(builder()).build()?
        } else {
            builder().dns_resolver(std::sync::Arc::new(crate::drive::PublicDnsResolver)).build()?
        };
        let lan_http = builder().build()?;
        Ok(Self { http, lan_http, links: Mutex::default() })
    }

    /// 返回 (地址, 是否来自缓存)
    async fn link(&self, manager: &DriveManager, drive_id: &str, fid: &str, fresh: bool) -> Result<(DownloadLink, bool)> {
        let key = (drive_id.to_owned(), fid.to_owned());
        if !fresh
            && let Some((link, at)) = self.links.lock().expect("links lock").get(&key)
            && at.elapsed() < LINK_TTL
        {
            return Ok((link.clone(), true));
        }
        let link = manager.drive(drive_id).await?.download_link(fid).await?;
        let mut links = self.links.lock().expect("links lock");
        links.retain(|_, (_, at)| at.elapsed() < LINK_TTL);
        links.insert(key, (link.clone(), Instant::now()));
        Ok((link, false))
    }

    /// pick 根据文件大小决定读取范围（None 读整个文件）；缓存的地址失效时重新获取一次
    async fn read<F>(&self, manager: &DriveManager, drive_id: &str, fid: &str, pick: F) -> Result<Chunk>
    where
        F: Fn(Option<u64>) -> Result<Option<(u64, u64)>>,
    {
        let mut fresh = false;
        loop {
            let (link, cached) = self.link(manager, drive_id, fid, fresh).await?;
            let range = pick(link.size)?;
            let http = if drive_id.starts_with("webdav-") { &self.lan_http } else { &self.http };
            let mut request = http.get(&link.url);
            for (name, value) in &link.headers {
                request = request.header(*name, value);
            }
            if let Some((start, end)) = range {
                request = request.header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
            }
            // 诊断留档：真实发送的头（重试分支也要用）
            let sent_headers = request
                .try_clone()
                .and_then(|r| r.build().ok())
                .map(|r| {
                    r.headers()
                        .iter()
                        .map(|(n, v)| redact_header(n.as_str(), &String::from_utf8_lossy(v.as_bytes())))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let response = request.send().await?;
            let status = response.status();
            // 要求了 Range 却返回 200 说明服务器忽略了 Range，整个读进来可能非常大
            let ok = match range {
                Some(_) => status == reqwest::StatusCode::PARTIAL_CONTENT,
                None => status.is_success(),
            };
            if ok {
                let body = response.bytes().await?.to_vec();
                let range = range.map(|(start, end)| (start, end.min(start + (body.len() as u64).max(1) - 1)));
                return Ok(Chunk { size: link.size, range, body });
            }
            // 服务器忽略 Range、返回整个文件（光鸭云盘就是这样）：边读边丢，只留需要的那段，读够就断开
            if let Some((start, end)) = range
                && status == reqwest::StatusCode::OK
                && start <= RANGE_SKIP_LIMIT
            {
                let body = read_window(response, start, end).await?;
                let range = Some((start, end.min(start + (body.len() as u64).max(1) - 1)));
                return Ok(Chunk { size: link.size, range, body });
            }
            if cached && matches!(status.as_u16(), 403 | 410) {
                fresh = true;
                continue;
            }
            // 记下 CDN 的拒绝原因：OSS 风格的 403 响应体带 StringToSign / CanonicalRequest，
            // 能直接看出服务端签了哪些头，和我们实际发送的差在哪
            if status.as_u16() == 403 {
                let body = response.text().await.unwrap_or_default();
                let host = link.url.split('/').nth(2).unwrap_or("").to_owned();
                let query = link.url.split('?').nth(1).unwrap_or("").to_owned();
                eprintln!(
                    "[allpan] 预览读取 403：主机 {host}\n  发送的头：{sent_headers:?}\n  链接签名参数：{}\n  响应体：{}",
                    query.chars().take(600).collect::<String>(),
                    body.chars().take(4000).collect::<String>()
                );
            }
            return Err(AppError::Api(format!("读取文件失败（HTTP {status}）")));
        }
    }

    pub async fn text(&self, manager: &DriveManager, drive_id: &str, fid: &str) -> Result<TextPreview> {
        let chunk = self
            .read(manager, drive_id, fid, |size| {
                Ok(match size {
                    Some(0) => None,
                    Some(size) => Some((0, size.min(TEXT_LIMIT) - 1)),
                    None => Some((0, TEXT_LIMIT - 1)),
                })
            })
            .await?;
        let mut body = chunk.body;
        if body.contains(&0) {
            return Err(AppError::Invalid("不是文本文件，无法预览".into()));
        }
        let read = body.len() as u64;
        let truncated = chunk.size.map_or(read >= TEXT_LIMIT, |size| size > read);
        // 截断处可能切开了一个多字节字符，去掉末尾不完整的部分
        if truncated
            && let Err(e) = std::str::from_utf8(&body)
            && e.error_len().is_none()
        {
            body.truncate(e.valid_up_to());
        }
        let text = String::from_utf8_lossy(&body);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
        Ok(TextPreview { text, truncated })
    }
}

/// 诊断日志脱敏：凭据类头的值不能进终端/日志（Cookie 型网盘的头就是完整账号凭据），
/// 只留头名与长度；其余头（UA/Referer/Range 等 OSS 签名排障要用）保留原值
fn redact_header(name: &str, value: &str) -> String {
    const SENSITIVE: [&str; 5] =
        ["cookie", "authorization", "proxy-authorization", "x-api-key", "x-auth-token"];
    if SENSITIVE.iter().any(|s| name.eq_ignore_ascii_case(s)) {
        format!("{name}: <凭据已脱敏，长度 {}>", value.len())
    } else {
        format!("{name}: {value}")
    }
}

/// 从完整响应里取出 [start, end] 这一段：前面的边读边丢，取够就丢掉连接，不读剩下的
async fn read_window(response: reqwest::Response, start: u64, end: u64) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut offset = 0u64;
    let mut body = Vec::with_capacity((end - start + 1).min(MAX_CHUNK) as usize);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let chunk_end = offset + chunk.len() as u64;
        if chunk_end > start {
            let from = start.saturating_sub(offset) as usize;
            let to = ((end + 1).min(chunk_end) - offset) as usize;
            body.extend_from_slice(&chunk[from..to]);
        }
        offset = chunk_end;
        if offset > end {
            break;
        }
    }
    Ok(body)
}

/// 允许跨域读预览流的 origin：只有应用自身窗口（生产 tauri:// 与开发 vite）。
/// 不再用 `*`：任何被加载进 webview 的远程内容都能凭它拉取 allpan:// 的文件字节
const APP_ORIGINS: [&str; 4] = [
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
];

/// 请求 Origin 在白名单里就回显它（CORS 凭据模式要求精确匹配，不能用 *）
fn cors_origin(request: &Request<Vec<u8>>) -> Option<String> {
    let origin = request.headers().get(header::ORIGIN)?.to_str().ok()?;
    APP_ORIGINS
        .iter()
        .any(|o| o.eq_ignore_ascii_case(origin))
        .then(|| origin.to_owned())
}

/// 自定义协议入口，在异步任务里处理，不阻塞 webview
pub fn handle<R: Runtime>(ctx: UriSchemeContext<'_, R>, request: Request<Vec<u8>>, responder: UriSchemeResponder) {
    let app = ctx.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        let response = serve(&app, &request).await.unwrap_or_else(|e| {
            eprintln!("[allpan] 预览失败：{e}");
            error_response(&e, cors_origin(&request))
        });
        responder.respond(response);
    });
}

async fn serve<R: Runtime>(app: &AppHandle<R>, request: &Request<Vec<u8>>) -> Result<Response<Vec<u8>>> {
    let (drive_id, fid) = parse_target(request.uri().path())?;
    let ext = query_param(request.uri().query().unwrap_or(""), "ext").unwrap_or_default();
    let range = request.headers().get(header::RANGE).and_then(|v| v.to_str().ok());
    let not_ready = || AppError::Internal("预览尚未就绪".into());
    let preview = app.try_state::<Preview>().ok_or_else(not_ready)?;
    let manager = app.try_state::<DriveManager>().ok_or_else(not_ready)?;
    let chunk = preview.read(&manager, &drive_id, &fid, |size| plan(range, size)).await?;

    let builder = Response::builder()
        .header(header::CONTENT_TYPE, mime_for(&ext))
        .header(header::CONTENT_LENGTH, chunk.body.len())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store");
    let builder = match cors_origin(request) {
        Some(o) => builder
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, o)
            .header(header::VARY, "Origin"),
        None => builder,
    };
    let builder = match (chunk.range, chunk.size) {
        (Some((start, end)), Some(size)) => builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")),
        _ => builder.status(StatusCode::OK),
    };
    builder.body(chunk.body).map_err(|e| AppError::Internal(e.to_string()))
}

fn error_response(e: &AppError, origin: Option<String>) -> Response<Vec<u8>> {
    let status = match e {
        AppError::Invalid(_) => StatusCode::BAD_REQUEST,
        AppError::Auth(_) => StatusCode::UNAUTHORIZED,
        _ => StatusCode::BAD_GATEWAY,
    };
    let builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8");
    let builder = match origin {
        Some(o) => builder
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, o)
            .header(header::VARY, "Origin"),
        None => builder,
    };
    builder
        .body(e.to_string().into_bytes())
        .expect("固定的响应头总是合法的")
}

/// 路径是 "/{driveId}/{fid}" 整体百分号编码后的结果（前端 convertFileSrc 生成）
fn parse_target(path: &str) -> Result<(String, String)> {
    let invalid = || AppError::Invalid("无效的预览地址".into());
    let decoded = percent_decode_str(path.trim_start_matches('/')).decode_utf8().map_err(|_| invalid())?;
    let (drive_id, fid) = decoded.split_once('/').ok_or_else(invalid)?;
    if drive_id.is_empty() || fid.is_empty() {
        return Err(invalid());
    }
    Ok((drive_id.to_owned(), fid.to_owned()))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| percent_decode_str(v).decode_utf8().ok())
        .map(|v| v.to_ascii_lowercase())
}

/// 根据浏览器的 Range 请求和文件大小决定读取范围
fn plan(range: Option<&str>, size: Option<u64>) -> Result<Option<(u64, u64)>> {
    match (range, size) {
        (_, Some(0)) | (_, None) => Ok(None),
        (Some(header), Some(size)) => parse_range(header, size)
            .map(Some)
            .ok_or_else(|| AppError::Invalid("请求的范围无效".into())),
        (None, Some(size)) if size > FULL_LIMIT => Err(AppError::Invalid("文件太大，无法预览".into())),
        (None, Some(_)) => Ok(None),
    }
}

/// 只处理第一个区间，结果限制在 MAX_CHUNK 以内（含两端）
fn parse_range(header: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.trim().parse().ok()?;
        if n == 0 {
            return None;
        }
        (size.saturating_sub(n), size - 1)
    } else {
        let start: u64 = a.trim().parse().ok()?;
        let end = if b.trim().is_empty() { size - 1 } else { b.trim().parse::<u64>().ok()?.min(size - 1) };
        (start, end)
    };
    if start > end || start >= size {
        return None;
    }
    Some((start, end.min(start + MAX_CHUNK - 1)))
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        // mov 多为 H.264，按 mp4 交给播放器能播的更多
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
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing() {
        let size = 10 * MB;
        assert_eq!(parse_range("bytes=0-", size), Some((0, MAX_CHUNK - 1)));
        assert_eq!(parse_range("bytes=100-199", size), Some((100, 199)));
        assert_eq!(parse_range("bytes=-500", size), Some((size - 500, size - 1)));
        assert_eq!(parse_range("bytes=0-99999999999", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=5-2", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
        assert_eq!(parse_range("bytes=0-", 0), None);
    }

    #[test]
    fn read_plan() {
        assert_eq!(plan(None, Some(0)).unwrap(), None);
        assert_eq!(plan(None, Some(MB)).unwrap(), None);
        assert!(plan(None, Some(FULL_LIMIT + 1)).is_err());
        assert_eq!(plan(Some("bytes=0-"), Some(MB)).unwrap(), Some((0, MB - 1)));
    }

    #[test]
    fn target_and_query() {
        // convertFileSrc 会把 "/" 和 ":" 也编码
        let (drive, fid) = parse_target("/alipan-1a2b%2Fdrive123%3Afile456").unwrap();
        assert_eq!((drive.as_str(), fid.as_str()), ("alipan-1a2b", "drive123:file456"));
        assert!(parse_target("/only-drive").is_err());
        assert_eq!(query_param("ext=MP4&x=1", "ext").as_deref(), Some("mp4"));
        assert_eq!(query_param("x=1", "ext"), None);
    }
}
