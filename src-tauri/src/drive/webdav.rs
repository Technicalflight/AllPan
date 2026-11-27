//! WebDAV 通用驱动：坚果云、Nextcloud / ownCloud、AList、群晖等 NAS 都走这套标准协议。
//!
//! fid 是相对服务器地址的路径：根目录为 "/"，其余以 "/" 开头、不带结尾斜杠。
//! 服务器地址由用户自己填写，允许是局域网地址（NAS 的常见用法），所以下载地址不做公网校验。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use chrono::{DateTime, Local};
use futures_util::StreamExt;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use reqwest::{Method, StatusCode, header};
use tokio_util::codec::{BytesCodec, FramedRead};

use super::{
    DownloadLink, Drive, DriveFile, Quota, ShareLink, ShareOptions, TIME_FORMAT, UploadCtx, UploadProgress, now_time,
};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;

/// 路径段里除这几个字符外都转义
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const LIST_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/></d:prop></d:propfind>"#;
const QUOTA_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>"#;
/// 整个文件一次 PUT，不受账号客户端 30 秒总超时的限制
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

pub struct WebDav {
    http: reqwest::Client,
    /// 服务器地址，不带结尾斜杠，如 https://dav.jianguoyun.com/dav
    base: String,
    /// 地址里的路径部分（已解码、不带结尾斜杠），用来把 href 还原成 fid
    base_path: String,
    /// Basic 认证头；匿名访问时为 None
    auth: Option<String>,
}

/// PROPFIND 返回的一条 response
#[derive(Debug, Default)]
struct Prop {
    href: String,
    is_dir: bool,
    size: Option<u64>,
    modified: Option<String>,
    used: Option<u64>,
    available: Option<u64>,
}

impl WebDav {
    pub async fn login(http: reqwest::Client, credentials: &Credentials) -> Result<Self> {
        let raw = credentials.get("url").map(|s| s.trim()).unwrap_or_default();
        if raw.is_empty() {
            return Err(AppError::Invalid("请填写 WebDAV 服务器地址".into()));
        }
        let invalid = || AppError::Invalid("WebDAV 地址格式不对，应以 http:// 或 https:// 开头".into());
        let url = reqwest::Url::parse(raw).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(invalid());
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(AppError::Invalid("WebDAV 地址不能带 ? 或 # 后面的部分".into()));
        }
        let username = credentials.get("username").map(|s| s.trim()).unwrap_or_default();
        // 密码原样使用，首尾空格也可能是密码的一部分
        let password = credentials.get("password").map(String::as_str).unwrap_or_default();
        let auth = (!username.is_empty() || !password.is_empty()).then(|| {
            let token = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
            format!("Basic {token}")
        });
        let drive = Self {
            http,
            base: url.as_str().trim_end_matches('/').to_owned(),
            base_path: decode(url.path().trim_end_matches('/')),
            auth,
        };
        // 登录时就确认地址和账号可用，免得添加后才发现连不上
        drive.propfind(&drive.dir_url("/"), "0", LIST_BODY).await?;
        Ok(drive)
    }

    fn url(&self, fid: &str) -> String {
        let mut url = self.base.clone();
        for segment in fid.split('/').filter(|s| !s.is_empty()) {
            url.push('/');
            url.extend(utf8_percent_encode(segment, SEGMENT));
        }
        url
    }

    /// 目录地址带结尾斜杠，部分服务器（如 Nextcloud）对目录的 PROPFIND / MKCOL 要求这样
    fn dir_url(&self, fid: &str) -> String {
        let mut url = self.url(fid);
        url.push('/');
        url
    }

    fn request(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
        let builder = self.http.request(method, url);
        match &self.auth {
            Some(auth) => builder.header(header::AUTHORIZATION, auth),
            None => builder,
        }
    }

    async fn propfind(&self, url: &str, depth: &'static str, body: &'static str) -> Result<Vec<Prop>> {
        let response = self
            .request(method("PROPFIND"), url)
            .header("Depth", depth)
            .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
            .body(body)
            .send()
            .await?;
        let text = check(response, "读取目录")?.text().await?;
        parse_multistatus(&text)
    }

    /// 服务器返回的 href 可能是绝对路径或完整 URL，统一还原成 fid；不在服务器地址下的返回 None
    fn fid_of(&self, href: &str) -> Option<String> {
        let href = href.trim();
        let path = if href.starts_with("http://") || href.starts_with("https://") {
            reqwest::Url::parse(href).ok()?.path().to_owned()
        } else {
            href.to_owned()
        };
        let path = decode(&path);
        let rest = path.strip_prefix(&self.base_path)?;
        // 防止 /dav 匹配到 /dav2/...
        if !rest.is_empty() && !rest.starts_with('/') {
            return None;
        }
        Some(normalize(rest))
    }

    /// MOVE / COPY 到 target_fid 目录下，保留原文件名
    async fn transfer(&self, verb: &'static str, fids: &[String], target_fid: &str) -> Result<()> {
        let action = if verb == "MOVE" { "移动" } else { "复制" };
        for fid in fids {
            let fid = normalize(fid);
            let name = fid.rsplit('/').next().filter(|n| !n.is_empty()).ok_or_else(|| {
                AppError::Invalid(format!("不能{action}根目录"))
            })?;
            let destination = self.url(&join(target_fid, name));
            self.relocate(verb, &fid, &destination, action).await?;
        }
        Ok(())
    }

    async fn relocate(&self, verb: &'static str, fid: &str, destination: &str, action: &str) -> Result<()> {
        let response = self
            .request(method(verb), &self.url(fid))
            .header("Destination", destination)
            .header("Overwrite", "F")
            .send()
            .await?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Err(AppError::Invalid("目标位置已有同名文件".into()));
        }
        check(response, action)?;
        Ok(())
    }

    /// fid 对应的文件或文件夹是否存在，存在时返回它是不是文件夹
    async fn stat(&self, fid: &str) -> Result<Option<bool>> {
        let response = self
            .request(method("PROPFIND"), &self.url(fid))
            .header("Depth", "0")
            .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
            .body(LIST_BODY)
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let text = check(response, "读取文件信息")?.text().await?;
        Ok(Some(parse_multistatus(&text)?.into_iter().next().is_some_and(|p| p.is_dir)))
    }

    /// 在 parent_fid 下找一个没被占用的名字：报告.docx → 报告 (1).docx → 报告 (2).docx …
    async fn free_name(&self, parent_fid: &str, name: &str) -> Result<String> {
        if self.stat(&join(parent_fid, name)).await?.is_none() {
            return Ok(name.to_owned());
        }
        // 只把最后一个点后面当扩展名；.bashrc 这种以点开头的整个算文件名
        let (stem, ext) = match name.rfind('.') {
            Some(dot) if dot > 0 => name.split_at(dot),
            _ => (name, ""),
        };
        for n in 1..1000 {
            let candidate = format!("{stem} ({n}){ext}");
            if self.stat(&join(parent_fid, &candidate)).await?.is_none() {
                return Ok(candidate);
            }
        }
        Err(AppError::Invalid("同名文件太多，请先改名再上传".into()))
    }

    /// MKCOL 已存在时返回 Ok(false)
    async fn mkcol(&self, fid: &str) -> Result<bool> {
        let response = self.request(method("MKCOL"), &self.dir_url(fid)).send().await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(false);
        }
        check(response, "新建文件夹")?;
        Ok(true)
    }
}

#[async_trait]
impl Drive for WebDav {
    async fn quota(&self) -> Result<Quota> {
        let props = self.propfind(&self.dir_url("/"), "0", QUOTA_BODY).await?;
        let prop = props.into_iter().next().unwrap_or_default();
        let used = prop.used.unwrap_or_default();
        // 不报告容量的服务器（很多 NAS、AList）总量记 0，侧边栏就不显示容量条
        let total = prop.available.map_or(0, |available| used + available);
        Ok(Quota { used, total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        let dir = normalize(fid);
        let props = self.propfind(&self.dir_url(&dir), "1", LIST_BODY).await?;
        // 一条都对不上服务器地址，多半是反向代理改了路径前缀；直接显示空目录会让人以为文件丢了
        if !props.is_empty() && props.iter().all(|prop| self.fid_of(&prop.href).is_none()) {
            eprintln!("[allpan] WebDAV 返回的路径都不在 {} 下，例如 {}", self.base_path, props[0].href);
            return Err(AppError::Api("服务器返回的文件路径和填写的地址对不上，请检查 WebDAV 地址的路径部分".into()));
        }
        let files = props
            .into_iter()
            .filter_map(|prop| {
                let fid = self.fid_of(&prop.href)?;
                // 结果里第一条是目录本身
                if fid == dir {
                    return None;
                }
                let name = fid.rsplit('/').next()?.to_owned();
                Some(DriveFile {
                    name,
                    is_dir: prop.is_dir,
                    size: if prop.is_dir { None } else { prop.size },
                    time: prop.modified.as_deref().and_then(format_http_date),
                    fid,
                })
            })
            .collect();
        Ok(files)
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let name = check_name(name)?;
        let fid = join(parent_fid, name);
        if !self.mkcol(&fid).await? {
            return Err(AppError::Invalid("已有同名文件或文件夹".into()));
        }
        Ok(DriveFile { fid, name: name.to_owned(), is_dir: true, size: None, time: Some(now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let name = check_name(name)?;
        let fid = normalize(fid);
        if fid == "/" {
            return Err(AppError::Invalid("不能重命名根目录".into()));
        }
        let parent = fid.rsplit_once('/').map_or("/", |(parent, _)| parent);
        let destination = self.url(&join(parent, name));
        self.relocate("MOVE", &fid, &destination, "重命名").await
    }

    /// WebDAV 没有回收站，删除即彻底删除
    async fn delete(&self, fids: &[String]) -> Result<()> {
        for fid in fids {
            let fid = normalize(fid);
            if fid == "/" {
                return Err(AppError::Invalid("不能删除根目录".into()));
            }
            let response = self.request(Method::DELETE, &self.url(&fid)).send().await?;
            if response.status() != StatusCode::NOT_FOUND {
                check(response, "删除")?;
            }
        }
        Ok(())
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let url = self.url(&normalize(fid));
        // 拿一下文件大小，分段下载需要；失败了交给下载器自己探测
        let size = self.propfind(&url, "0", LIST_BODY).await.ok().and_then(|props| props.into_iter().next()?.size);
        let headers = self.auth.iter().map(|auth| ("Authorization", auth.clone())).collect();
        Ok(DownloadLink { url, size, headers })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        let fid = join(parent_fid, check_name(name)?);
        // 405 只说明这个名字被占了，占着的也可能是同名文件，往里传会得到含糊的 409
        if !self.mkcol(&fid).await? && self.stat(&fid).await? != Some(true) {
            return Err(AppError::Invalid(format!("「{name}」已经是一个文件，无法作为文件夹上传")));
        }
        Ok(fid)
    }

    /// 同名文件不覆盖（WebDAV 没有回收站，覆盖了就找不回来），自动改名为「名字 (1).扩展名」
    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let name = self.free_name(parent_fid, check_name(name)?).await?;
        let fid = join(parent_fid, &name);
        let file = tokio::fs::File::open(src).await?;
        let size = file.metadata().await?.len();
        // 整个文件一次 PUT，没有续传信息
        (ctx.checkpoint)(None);
        (ctx.progress)(UploadProgress::Uploading(0));
        let progress = Arc::clone(&ctx.progress);
        let mut done = 0u64;
        let stream = FramedRead::new(file, BytesCodec::new()).map(move |chunk| {
            if let Ok(bytes) = &chunk {
                done += bytes.len() as u64;
                progress(UploadProgress::Uploading(done));
            }
            chunk
        });
        let request = self
            .request(Method::PUT, &self.url(&fid))
            // 带上长度避免分块传输，坚果云等服务器不接受 chunked 上传
            .header(header::CONTENT_LENGTH, size)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .timeout(UPLOAD_TIMEOUT)
            .body(reqwest::Body::wrap_stream(stream));
        let response = tokio::select! {
            response = request.send() => response?,
            () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
        };
        check(response, "上传")?;
        (ctx.progress)(UploadProgress::Uploading(size));
        Ok(())
    }

    async fn share(&self, _fids: &[String], _options: &ShareOptions) -> Result<ShareLink> {
        Err(AppError::Unsupported("WebDAV 分享"))
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.transfer("MOVE", fids, target_fid).await
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.transfer("COPY", fids, target_fid).await
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("WebDAV 回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("WebDAV 回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("WebDAV 回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("WebDAV 回收站"))
    }
}

fn method(name: &'static str) -> Method {
    Method::from_bytes(name.as_bytes()).expect("WebDAV 方法名合法")
}

fn check(response: reqwest::Response, action: &str) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(match status {
        StatusCode::UNAUTHORIZED => AppError::Auth("WebDAV 用户名或密码错误".into()),
        StatusCode::FORBIDDEN => AppError::Api(format!("{action}失败：没有权限")),
        StatusCode::NOT_FOUND => AppError::Api(format!("{action}失败：路径不存在，请检查服务器地址")),
        StatusCode::INSUFFICIENT_STORAGE => AppError::Api(format!("{action}失败：空间不足")),
        _ => AppError::Api(format!("{action}失败（HTTP {status}）")),
    })
}

fn check_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(AppError::Invalid("名称不能为空，也不能包含 / 或 \\".into()));
    }
    Ok(name)
}

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// 去掉多余和结尾的斜杠：根目录为 "/"，其余形如 "/a/b"
fn normalize(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    format!("/{}", segments.join("/"))
}

fn join(parent: &str, name: &str) -> String {
    let parent = normalize(parent);
    if parent == "/" { format!("/{name}") } else { format!("{parent}/{name}") }
}

/// getlastmodified 是 HTTP 日期（RFC 1123），个别服务器给 RFC 3339
fn format_http_date(text: &str) -> Option<String> {
    let text = text.trim();
    let time = DateTime::parse_from_rfc2822(text).or_else(|_| DateTime::parse_from_rfc3339(text)).ok()?;
    Some(time.with_timezone(&Local).format(TIME_FORMAT).to_string())
}

/// 解析 207 Multi-Status；只按本地名匹配元素，不管命名空间前缀（d:、D:、lp1: 都有）
fn parse_multistatus(xml: &str) -> Result<Vec<Prop>> {
    let invalid = || AppError::Api("WebDAV 返回的内容无法解析".into());
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut props = Vec::new();
    let mut current: Option<Prop> = None;
    let mut field: Option<Vec<u8>> = None;
    let mut in_type = false;
    loop {
        match reader.read_event().map_err(|_| invalid())? {
            Event::Start(e) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                match name.as_slice() {
                    b"response" => current = Some(Prop::default()),
                    b"resourcetype" => in_type = true,
                    b"collection" if in_type => mark_dir(&mut current),
                    _ => {}
                }
                field = Some(name);
            }
            Event::Empty(e) => {
                if in_type && e.local_name().as_ref().eq_ignore_ascii_case(b"collection") {
                    mark_dir(&mut current);
                }
            }
            Event::Text(text) => {
                let text = text.unescape().map_err(|_| invalid())?;
                apply(&mut current, field.as_deref(), &text);
            }
            Event::CData(text) => {
                let text = String::from_utf8_lossy(&text.into_inner()).into_owned();
                apply(&mut current, field.as_deref(), &text);
            }
            Event::End(e) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                match name.as_slice() {
                    b"response" => props.extend(current.take()),
                    b"resourcetype" => in_type = false,
                    _ => {}
                }
                field = None;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(props)
}

fn mark_dir(current: &mut Option<Prop>) {
    if let Some(prop) = current.as_mut() {
        prop.is_dir = true;
    }
}

fn apply(current: &mut Option<Prop>, field: Option<&[u8]>, text: &str) {
    let (Some(prop), Some(field)) = (current.as_mut(), field) else { return };
    let text = text.trim();
    match field {
        b"href" => prop.href.push_str(text),
        b"getcontentlength" => prop.size = text.parse().ok(),
        b"getlastmodified" => prop.modified = Some(text.to_owned()),
        b"quota-used-bytes" => prop.used = text.parse().ok(),
        // 不知道剩余空间时有的服务器返回负数，解析失败就当没有
        b"quota-available-bytes" => prop.available = text.parse().ok(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(base: &str) -> WebDav {
        let url = reqwest::Url::parse(base).unwrap();
        WebDav {
            http: reqwest::Client::new(),
            base: url.as_str().trim_end_matches('/').to_owned(),
            base_path: decode(url.path().trim_end_matches('/')),
            auth: None,
        }
    }

    #[test]
    fn paths() {
        assert_eq!(normalize(""), "/");
        assert_eq!(normalize("//a//b/"), "/a/b");
        assert_eq!(join("/", "x"), "/x");
        assert_eq!(join("/a/", "x"), "/a/x");
        assert!(check_name("a/b").is_err());
        assert!(check_name("..").is_err());
        assert_eq!(check_name(" 文件 ").unwrap(), "文件");
    }

    #[test]
    fn urls_and_hrefs() {
        let dav = drive("https://dav.jianguoyun.com/dav/");
        assert_eq!(dav.url("/"), "https://dav.jianguoyun.com/dav");
        assert_eq!(dav.dir_url("/"), "https://dav.jianguoyun.com/dav/");
        assert_eq!(dav.url("/我的 文件/a#b.txt"), "https://dav.jianguoyun.com/dav/%E6%88%91%E7%9A%84%20%E6%96%87%E4%BB%B6/a%23b.txt");
        assert_eq!(dav.fid_of("/dav/").as_deref(), Some("/"));
        assert_eq!(dav.fid_of("/dav/%E6%88%91%E7%9A%84/").as_deref(), Some("/我的"));
        assert_eq!(dav.fid_of("https://dav.jianguoyun.com/dav/a%20b.txt").as_deref(), Some("/a b.txt"));
        assert_eq!(dav.fid_of("/dav2/x"), None);
        assert_eq!(dav.fid_of("/other/x"), None);

        let root = drive("http://192.168.1.10:5005");
        assert_eq!(root.url("/a"), "http://192.168.1.10:5005/a");
        assert_eq!(root.fid_of("/a/b/").as_deref(), Some("/a/b"));
    }

    #[test]
    fn multistatus() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/</D:href>
    <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype>
      <D:getlastmodified>Mon, 12 Jan 1998 09:25:56 GMT</D:getlastmodified></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status></D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/a%26b.txt</D:href>
    <D:propstat><D:prop><D:resourcetype/><D:getcontentlength>1234</D:getcontentlength>
      <D:quota-available-bytes>-3</D:quota-available-bytes></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status></D:propstat>
  </D:response>
  <d:response xmlns:d="DAV:">
    <d:href>/dav/x&amp;y/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection></d:collection></d:resourcetype></d:prop></d:propstat>
  </d:response>
</D:multistatus>"#;
        let props = parse_multistatus(xml).unwrap();
        assert_eq!(props.len(), 3);
        assert!(props[0].is_dir);
        assert!(format_http_date(props[0].modified.as_deref().unwrap()).is_some());
        assert!(!props[1].is_dir);
        assert_eq!(props[1].size, Some(1234));
        assert_eq!(props[1].available, None);
        assert_eq!(props[2].href, "/dav/x&y/");
        assert!(props[2].is_dir);
    }
}
