//! 中国移动云盘（139 / 和彩云）个人网盘：网页版的 personal-kd-njs 管理接口。
//!
//! 接口与签名参照 YunX（C139Api）：明文 JSON，`Authorization` 加 `mcloud-sign`，
//! 网关还要求整套渠道头，缺了会返回 HTTP 404 + code 04000005。
//! 登录态是 yun.139.com 网页版 Cookie 里的 `authorization`（"Basic base64(pc:账号:token)"）。
//! 根目录 fid 为 "/"。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use base64::Engine;
use futures_util::StreamExt;
use md5::{Digest, Md5};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::codec::{BytesCodec, FramedRead};

use super::{
    DownloadLink, Drive, DriveFile, OpenedShare, Quota, ShareDownload, ShareLink, ShareOptions, TIME_FORMAT, UploadCtx,
    UploadProgress, format_time, now_time, public_url, share_session,
};
use crate::error::{AppError, Result};
use crate::secrets::Credentials;
use crate::share_link::C139_KOULING;

const API: &str = "https://personal-kd-njs.yun.139.com/hcy";
const QUOTA_URL: &str = "https://user-njs.yun.139.com/user/disk/quota/detail";
const SHARE_URL: &str = "https://yun.139.com/orchestration/personalCloud-rebuild/outlink/v1.0/getOutLink";
const ORIGIN: &str = "https://yun.139.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// 渠道头的值来自网页版抓包，缺任何一个都会被网关当成认证失败
const CHANNEL_SOURCE: &str = "10000034";
const DEVICE_INFO: &str = "||9|7.17.9|chrome|116.0.0.0|2cdaf7ada9e353c70eba99092e177991||windows 10||zh-CN|||";
const CLIENT_INFO: &str = "||9|7.17.9|chrome|116.0.0.0|2cdaf7ada9e353c70eba99092e177991||windows 10||zh-CN|||dW5kZWZpbmVk||";
const PAGE_SIZE: u32 = 100;
const MAX_PAGES: usize = 200;
/// 服务端签发分片地址时一批最多 100 个
const PARTS_PER_BATCH: usize = 100;
const PART_TIMEOUT: Duration = Duration::from_secs(3600);
/// 移动 / 复制 / 删除都是异步任务
const TASK_POLL: Duration = Duration::from_secs(1);
const TASK_MAX_POLLS: usize = 120;
/// 分享接口（share-kd-njs）：请求体 AES-128-CBC 加密，所有账号共用一把固定密钥
const SHARE_API: &str = "https://share-kd-njs.yun.139.com/yun-share/richlifeApp/devapp";
const SHARE_AES_KEY: &[u8; 16] = b"PVGDwmcvfs1uV3d1";
/// 口令接口（XML）用 App 里的 24 字节密钥，和上面的不能混用
const KOULING_AES_KEY: &[u8; 24] = b"2olBaQGYnEKoStYomsd1n7ax";
/// 口令接口要的 App 渠道信息
const KOULING_APP_VERSION: &str = "13.2.4";
const KOULING_CHANNEL: &str = "10000023";
const KOULING_MM_SOURCE: &str = "021";
/// 分享列表里文件的 fid 带这个前缀：转存时文件和文件夹要分开传
const SHARE_FILE: &str = "f:";
/// 转存任务最多等这么多次（每次 1 秒）
const TRANSFER_MAX_POLLS: usize = 60;
const SHARE_UA: &str = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Mobile Safari/537.36";
/// 分享列表一页的条数（bNum..eNum）
const SHARE_PAGE: u64 = 200;
/// encodeURIComponent 不转义的字符
const URI_COMPONENT: &AsciiSet =
    &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');

pub struct C139 {
    http: reqwest::Client,
    authorization: String,
    /// 手机号，查容量和创建分享要用
    account: String,
    /// 整串 Cookie；查容量和创建分享要带上它和其中的 skey
    cookie: String,
    skey: Option<String>,
    /// 口令接口要的设备 ID，每次启动随机生成
    device_id: String,
}

impl C139 {
    pub async fn login(http: reqwest::Client, credentials: &Credentials) -> Result<Self> {
        let raw = credentials.get("cookie").map(|s| s.trim()).unwrap_or_default();
        let raw = raw.strip_prefix("Cookie:").unwrap_or(raw).trim();
        if raw.is_empty() {
            return Err(AppError::Invalid("请填写移动云盘的 Cookie".into()));
        }
        let authorization = authorization_from(raw).ok_or_else(|| {
            AppError::Invalid("Cookie 里没有 authorization，请确认复制的是已登录 yun.139.com 页面的 Cookie".into())
        })?;
        let account = account_from(&authorization)
            .ok_or_else(|| AppError::Invalid("authorization 格式不对，无法解析出账号".into()))?;
        let drive = Self {
            http,
            account,
            skey: cookie_value(raw, "skey"),
            device_id: uuid::Uuid::new_v4().simple().to_string(),
            cookie: if raw.starts_with("Basic ") { String::new() } else { raw.to_owned() },
            authorization,
        };
        // 登录时就列一次根目录，确认凭据可用
        drive.list_page("/", None, false).await?;
        Ok(drive)
    }

    /// 管理接口统一走这里：签名必须基于实际发送的明文 body
    async fn post(&self, url: &str, body: &Value, with_cookie: bool) -> Result<Value> {
        let body = serde_json::to_string(body)?;
        let mut builder = self
            .http
            .post(url)
            .header("Authorization", &self.authorization)
            .header("mcloud-sign", sign_header(&body))
            .header("x-yun-channel-source", CHANNEL_SOURCE)
            .header("x-yun-app-channel", CHANNEL_SOURCE)
            .header("x-huawei-channelSrc", CHANNEL_SOURCE)
            .header("mcloud-version", "7.17.9")
            .header("mcloud-client", "10701")
            .header("mcloud-channel", "1000101")
            .header("mcloud-route", "001")
            .header("x-yun-module-type", "100")
            .header("x-yun-api-version", "v1")
            .header("x-yun-svc-type", "1")
            .header("x-SvcType", "1")
            .header("caller", "web")
            .header("x-inner-ntwk", "2")
            .header("CMS-DEVICE", "default")
            .header("x-m4c-src", "10002")
            .header("x-m4c-caller", "PC")
            .header("X-Deviceinfo", DEVICE_INFO)
            .header("x-yun-client-info", CLIENT_INFO)
            .header("INNER-HCY-ROUTER-HTTPS", "1")
            .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(reqwest::header::USER_AGENT, UA)
            .header(reqwest::header::ORIGIN, ORIGIN)
            .header(reqwest::header::REFERER, format!("{ORIGIN}/"));
        if with_cookie && !self.cookie.is_empty() {
            builder = builder.header(reqwest::header::COOKIE, &self.cookie);
            if let Some(skey) = &self.skey {
                builder = builder.header("mcloud-skey", skey);
            }
        }
        let response = builder.body(body).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        // 认证失败时也是 JSON（HTTP 404 + code 04000005），先解析再判断
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            if status == reqwest::StatusCode::UNAUTHORIZED {
                AppError::Auth("移动云盘登录已失效，请重新复制 Cookie".into())
            } else {
                AppError::Api(format!("移动云盘请求失败（HTTP {status}）"))
            }
        })?;
        let code = match value.get("code") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let success = value.get("success").and_then(Value::as_bool).unwrap_or(true);
        if success && (code == "0" || code == "0000") {
            return Ok(value.get("data").cloned().unwrap_or(Value::Null));
        }
        if code == "04000005" || status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(AppError::Auth("移动云盘登录已失效，请重新复制 Cookie".into()));
        }
        let message = value.get("message").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("接口返回错误");
        Err(AppError::Api(format!("移动云盘：{message}（{code}）")))
    }

    async fn list_page(&self, parent: &str, cursor: Option<&str>, folders_only: bool) -> Result<(Vec<DriveFile>, Option<String>)> {
        let mut body = json!({
            "pageInfo": { "pageSize": PAGE_SIZE, "pageCursor": cursor },
            "orderBy": "updated_at",
            "orderDirection": "DESC",
            "parentFileId": parent,
        });
        if folders_only {
            body["type"] = json!("folder");
        }
        let data = self.post(&format!("{API}/file/list"), &body, false).await?;
        let files = data
            .get("items")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(to_file).collect())
            .unwrap_or_default();
        // 末页时 nextPageCursor 是 null
        let next = data.get("nextPageCursor").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_owned);
        Ok((files, next))
    }

    async fn list_all(&self, parent: &str, folders_only: bool) -> Result<Vec<DriveFile>> {
        let mut all: Vec<DriveFile> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        for page in 1..=MAX_PAGES {
            let (files, next) = self.list_page(parent, cursor.as_deref(), folders_only).await?;
            // 按更新时间翻页，时间相同的边界项可能重复出现
            all.extend(files.into_iter().filter(|f| seen.insert(f.fid.clone())));
            match next {
                // 游标没推进说明服务端回吐了同一页
                Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
                _ => return Ok(all),
            }
            if page == MAX_PAGES {
                return Err(super::too_many_pages(MAX_PAGES));
            }
        }
        Ok(all)
    }

    /// 提交异步任务（移动 / 复制 / 删除）并等它结束
    async fn run_task(&self, path: &str, body: Value, action: &str) -> Result<()> {
        let data = self.post(&format!("{API}{path}"), &body, false).await?;
        let Some(task_id) = data.get("taskId").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
            // 没有任务号时视为同步完成
            return Ok(());
        };
        for _ in 0..TASK_MAX_POLLS {
            let data = self.post(&format!("{API}/task/get"), &json!({ "taskId": task_id }), false).await?;
            let status = data.pointer("/taskInfo/status").and_then(Value::as_str).unwrap_or_default();
            match status {
                "Succeed" => return Ok(()),
                "Failed" | "PartialSucceed" => {
                    return Err(AppError::Api(format!("移动云盘{action}失败，可能有同名文件或文件已不存在")));
                }
                _ => tokio::time::sleep(TASK_POLL).await,
            }
        }
        Err(AppError::Api(format!("移动云盘{action}任务仍在处理中，请稍后刷新查看")))
    }

    async fn file_type(&self, fid: &str) -> Result<bool> {
        let data = self.post(&format!("{API}/file/get"), &json!({ "fileId": fid }), false).await?;
        Ok(data.get("type").and_then(Value::as_str) == Some("folder"))
    }

    /// 分享接口：body 加密发送，mcloud-sign 按明文算；列目录是匿名调用，取直链要带登录态
    async fn share_post(&self, action: &str, body: &Value, signed: bool) -> Result<Value> {
        let plain = serde_json::to_string(body)?;
        let mut builder = self
            .http
            .post(format!("{SHARE_API}/{action}"))
            // 网关据此选择解密方案，缺了业务层拿不到明文（9530）
            .header("hcy-cool-flag", "1")
            .header("x-deviceinfo", "||3|12.27.0|||||chrome 150.0.0.0|360X444|zh-cn|||")
            .header("x-huawei-channelsrc", "10245500")
            .header("x-mm-source", "0002")
            .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(reqwest::header::USER_AGENT, SHARE_UA)
            .header(reqwest::header::ORIGIN, ORIGIN)
            .header(reqwest::header::REFERER, format!("{ORIGIN}/"));
        if signed {
            builder = builder.header("Authorization", &self.authorization).header("mcloud-sign", sign_header(&plain));
        }
        let response = builder.body(share_encrypt(&plain)).send().await?;
        let status = response.status();
        let text = response.text().await?;
        // 响应一般是加密的；网关偶尔透传明文
        let value: Value = share_decrypt(text.trim())
            .and_then(|plain| serde_json::from_slice(&plain).ok())
            .or_else(|| serde_json::from_str(&text).ok())
            .ok_or_else(|| AppError::Api(format!("移动云盘分享接口返回了无法识别的内容（HTTP {status}）")))?;
        let code = match value.get("resultCode").or_else(|| value.get("code")) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if code == "9188" {
            return Err(AppError::Invalid("提取码不正确".into()));
        }
        if (!code.is_empty() && code != "0") || value.get("success").and_then(Value::as_bool) == Some(false) {
            let desc = value.get("desc").or_else(|| value.get("message")).and_then(Value::as_str).filter(|d| !d.is_empty());
            return Err(AppError::Api(format!("移动云盘分享：{}（{code}）", desc.unwrap_or("接口返回错误"))));
        }
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    }

    /// 列出分享里的一个目录（翻页拉全）；返回 (文件, 分享标题)
    async fn share_dir(&self, s: &ShareSession, dir: &str) -> Result<(Vec<DriveFile>, Option<String>)> {
        let mut files = Vec::new();
        let mut title = None;
        let mut begin = 1u64;
        let mut page = 0usize;
        loop {
            page += 1;
            super::check_page(page)?;
            let request = json!({
                // 列目录是匿名调用，account 必须为空串
                "account": "",
                "linkID": s.link_id,
                "passwd": s.code,
                "caSrt": 1,
                "coSrt": 1,
                "srtDr": 0,
                "bNum": begin,
                "pCaID": dir,
                "eNum": begin + SHARE_PAGE - 1,
            });
            let data = self.share_post("IOutLink/getOutLinkInfoV6", &json!({ "getOutLinkInfoReq": request }), false).await?;
            if title.is_none() {
                title = data.get("lkName").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
            }
            let mut count = 0u64;
            // 子文件夹在 caLst，文件在 coLst（coType 2 也是文件夹）
            for item in data.get("caLst").and_then(Value::as_array).into_iter().flatten() {
                count += 1;
                let (Some(id), Some(name)) = (item.get("caID").and_then(Value::as_str), item.get("caName").and_then(Value::as_str)) else {
                    continue;
                };
                files.push(DriveFile { fid: id.to_owned(), name: name.to_owned(), is_dir: true, size: None, time: share_time(item) });
            }
            for item in data.get("coLst").and_then(Value::as_array).into_iter().flatten() {
                count += 1;
                let (Some(id), Some(name)) = (item.get("coID").and_then(Value::as_str), item.get("coName").and_then(Value::as_str)) else {
                    continue;
                };
                let is_dir = item.get("coType").and_then(as_u64) == Some(2);
                files.push(DriveFile {
                    fid: if is_dir { id.to_owned() } else { format!("{SHARE_FILE}{id}") },
                    name: name.to_owned(),
                    is_dir,
                    size: if is_dir { None } else { item.get("coSize").and_then(as_u64) },
                    time: share_time(item),
                });
            }
            if count < SHARE_PAGE {
                return Ok((files, title));
            }
            begin += SHARE_PAGE;
        }
    }

    /// 139 会在这个接口明文返回提取码，官方网页也是这样自动填的
    async fn share_code(&self, link_id: &str) -> Option<String> {
        let request = json!({ "linkID": link_id, "isPasswd": 1, "account": "" });
        let data = self.share_post("IOutLink/getOutLinkGeneral", &json!({ "getOutLinkGeneralReq": request }), false).await.ok()?;
        data.pointer("/getOutLinkGeneralResp/outLinkGeneral/0/passwd")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
    }

    /// 口令接口：XML 用 AES-192 加密发送，响应一般也是加密的
    async fn kouling_post(&self, url: &str, xml: &str) -> Result<String> {
        let device = format!(
            "1|127.0.0.1|1|{KOULING_APP_VERSION}|Android|Android Device|{}|02-00-00-00-00-00|android 12|1080X2400|zh||||{KOULING_MM_SOURCE}|0|",
            self.device_id
        );
        let response = self
            .http
            .post(url)
            // 网关按这几个头选择密钥和路由，缺了同样的密文可能直接 HTTP 500
            .header("hcy-cool-flag", "1")
            .header("type-factory", "0")
            .header("Accept-Charset", "UTF-8")
            .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN")
            .header("x-DeviceInfo", &device)
            .header("x-yun-client-info", &device)
            .header("x-yun-app-channel", KOULING_CHANNEL)
            .header("x-huawei-channelSrc", KOULING_CHANNEL)
            .header("x-MM-Source", KOULING_MM_SOURCE)
            .header("x-SvcType", "1")
            .header("x-NetType", "1")
            .header("x-yun-user-agent", format!("android|Android Device|android 12|mCloud{KOULING_APP_VERSION}-{KOULING_MM_SOURCE}"))
            .header(reqwest::header::USER_AGENT, SHARE_UA)
            .header(reqwest::header::ORIGIN, ORIGIN)
            .header(reqwest::header::REFERER, format!("{ORIGIN}/"))
            // 和分享者账号绑定的口令要带登录态
            .header("Authorization", &self.authorization)
            .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=UTF-8")
            .body(kouling_encrypt(xml))
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            return Err(AppError::Api(format!("移动云盘口令查询失败（HTTP {status}）")));
        }
        if let Some(plain) = kouling_decrypt(&text) {
            return Ok(String::from_utf8_lossy(&plain).into_owned());
        }
        // 网关偶尔直接透传明文 XML
        if text.trim_start().starts_with('<') {
            return Ok(text);
        }
        Err(AppError::Api("移动云盘口令接口返回的内容无法解密".into()))
    }

    /// 口令 → 正式分享，返回 (分享会话, 标题)；第一段查询要带上用户给的提取码，否则有提取码的口令会报 9188
    async fn resolve_kouling(&self, kouling: &str, code: &str) -> Result<(ShareSession, String)> {
        // 纯中文口令的类型是 2，其他是 1
        let kind = if kouling.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) { 2 } else { 1 };
        let account = xml_text(&self.account);
        let bad_xml = || AppError::Api("移动云盘口令接口返回的 XML 无法解析".into());
        let info_xml = format!(
            "<getOutLinkInfoV6><getOutLinkInfoReq><account>{account}</account><bNum>1</bNum><caSrt>0</caSrt><coSrt>0</coSrt>\
             <eNum>100</eNum><isPasswd>{}</isPasswd><passwd>{}</passwd><linkCode>{}</linkCode>\
             <linkCodeType>{kind}</linkCodeType><pCaID>{}</pCaID><srtDr>1</srtDr></getOutLinkInfoReq></getOutLinkInfoV6>",
            u8::from(!code.is_empty()),
            xml_cdata(code),
            xml_cdata(kouling),
            xml_cdata("root"),
        );
        let reply = self.kouling_post(&format!("{SHARE_API}/IOutLink"), &info_xml).await?;
        let info = parse_reply(&reply, "getOutLinkInfoRes").ok_or_else(bad_xml)?;
        info.check()?;
        // 没给提取码时用服务端返回的
        let code = if code.is_empty() { info.field("passwd") } else { code.to_owned() };
        let general_xml = format!(
            "<getOutLinkGeneralV4><getOutLinkGeneralReq><account>{account}</account><linkID></linkID><passwd>{}</passwd>\
             <pCaID>{}</pCaID><caSrt>0</caSrt><coSrt>0</coSrt><srtDr>1</srtDr><bNum>1</bNum><eNum>100</eNum>\
             <isLinkCode>0</isLinkCode><linkCode>{}</linkCode><linkCodeType>{kind}</linkCodeType>\
             </getOutLinkGeneralReq></getOutLinkGeneralV4>",
            xml_cdata(&code),
            xml_cdata("root"),
            xml_cdata(kouling),
        );
        let reply = self.kouling_post(&format!("{SHARE_API}/saes_CYOutLink.IOutLink"), &general_xml).await?;
        let general = parse_reply(&reply, "outLink").ok_or_else(bad_xml)?;
        general.check()?;
        let mut link_id = general.field("linkID");
        if link_id.is_empty() {
            let url = general.field("url");
            let tail = url.split("/w/i/").nth(1).unwrap_or_default();
            link_id = tail.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
        }
        if link_id.is_empty() {
            return Err(AppError::Api("口令没有换到分享链接，可能已失效".into()));
        }
        let code = Some(general.field("passwd")).filter(|c| !c.is_empty()).unwrap_or(code);
        let title = Some(general.field("lkName")).filter(|t| !t.is_empty()).unwrap_or_else(|| info.field("lkName"));
        Ok((ShareSession { link_id, code }, title))
    }

    async fn upload_parts(&self, src: &Path, file_id: &str, upload_id: &str, first: Value, parts: &[Value], ctx: &UploadCtx) -> Result<()> {
        let mut batch = first;
        let mut done = 0u64;
        for (start_index, chunk) in parts.chunks(PARTS_PER_BATCH).enumerate().map(|(i, c)| (i * PARTS_PER_BATCH, c)) {
            if start_index > 0 {
                let body = json!({ "fileId": file_id, "uploadId": upload_id, "partInfos": chunk });
                batch = self.post(&format!("{API}/file/getUploadUrl"), &body, false).await?;
            }
            let urls = batch.get("partInfos").and_then(Value::as_array).cloned().unwrap_or_default();
            if urls.len() != chunk.len() {
                return Err(AppError::Api("移动云盘返回的分片地址不完整".into()));
            }
            for (offset, (part, address)) in chunk.iter().zip(&urls).enumerate() {
                let number = part["partNumber"].as_u64().unwrap_or_default();
                if address.get("partNumber").and_then(Value::as_u64) != Some(number) || number != (start_index + offset + 1) as u64 {
                    return Err(AppError::Api("移动云盘返回的分片顺序不对".into()));
                }
                let url = address.get("uploadUrl").and_then(Value::as_str).filter(|u| !u.is_empty())
                    .ok_or_else(|| AppError::Api("移动云盘没有返回分片上传地址".into()))?;
                public_url(url)?;
                let start = part["parallelHashCtx"]["partOffset"].as_u64().unwrap_or_default();
                let len = part["partSize"].as_u64().unwrap_or_default();
                let mut file = tokio::fs::File::open(src).await?;
                file.seek(std::io::SeekFrom::Start(start)).await?;
                let progress = Arc::clone(&ctx.progress);
                let base = done;
                let mut sent = 0u64;
                let stream = FramedRead::new(file.take(len), BytesCodec::new()).map(move |chunk| {
                    if let Ok(bytes) = &chunk {
                        sent += bytes.len() as u64;
                        progress(UploadProgress::Uploading(base + sent));
                    }
                    chunk
                });
                // 分片地址已签名，不能带 Authorization 和渠道头
                let request = self
                    .http
                    .put(url)
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .header(reqwest::header::CONTENT_LENGTH, len)
                    .header(reqwest::header::ORIGIN, ORIGIN)
                    .header(reqwest::header::REFERER, format!("{ORIGIN}/"))
                    .timeout(PART_TIMEOUT)
                    .body(reqwest::Body::wrap_stream(stream));
                let response = tokio::select! {
                    response = request.send() => response?,
                    () = ctx.cancel.cancelled() => return Err(AppError::Cancelled),
                };
                if !response.status().is_success() {
                    return Err(AppError::Api(format!("移动云盘分片上传失败（HTTP {}）", response.status())));
                }
                done += len;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Drive for C139 {
    async fn quota(&self) -> Result<Quota> {
        let body = json!({ "userDomainId": "", "commonAccountInfo": { "account": self.account, "accountType": 1 } });
        // 容量接口要 Cookie 和 skey；拿不到时不影响其他功能
        let Ok(data) = self.post(QUOTA_URL, &body, true).await else {
            return Ok(Quota::default());
        };
        const MB: u64 = 1024 * 1024;
        let total = data.get("diskSize").and_then(as_u64).unwrap_or_default() * MB;
        let used = data
            .pointer("/quotaList/0/usedSize")
            .and_then(as_u64)
            .map(|u| u * MB)
            .or_else(|| data.get("freeDiskSize").and_then(as_u64).map(|free| total.saturating_sub(free * MB)))
            .unwrap_or_default();
        Ok(Quota { used, total })
    }

    async fn list(&self, fid: &str) -> Result<Vec<DriveFile>> {
        self.list_all(fid, false).await
    }

    async fn create_folder(&self, parent_fid: &str, name: &str) -> Result<DriveFile> {
        let name = check_name(name)?;
        let body = json!({
            "parentFileId": parent_fid,
            "name": name,
            "description": "",
            "type": "folder",
            "fileRenameMode": "force_rename",
        });
        let data = self.post(&format!("{API}/file/create"), &body, false).await?;
        let fid = data.get("fileId").and_then(Value::as_str).filter(|f| !f.is_empty())
            .ok_or_else(|| AppError::Api("移动云盘没有返回新文件夹的 ID".into()))?;
        let name = data.get("fileName").and_then(Value::as_str).unwrap_or(name);
        Ok(DriveFile { fid: fid.to_owned(), name: name.to_owned(), is_dir: true, size: None, time: Some(now_time()) })
    }

    async fn rename(&self, fid: &str, name: &str) -> Result<()> {
        let body = json!({ "fileId": fid, "name": check_name(name)?, "description": "" });
        self.post(&format!("{API}/file/update"), &body, false).await?;
        Ok(())
    }

    /// 移入回收站
    async fn delete(&self, fids: &[String]) -> Result<()> {
        self.run_task("/recyclebin/batchTrash", json!({ "fileIds": fids }), "删除").await
    }

    async fn download_link(&self, fid: &str) -> Result<DownloadLink> {
        let data = self.post(&format!("{API}/file/getDownloadUrl"), &json!({ "fileId": fid }), false).await?;
        let url = data.get("url").and_then(Value::as_str).filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(url)?;
        Ok(DownloadLink {
            url: url.to_owned(),
            size: data.get("size").and_then(as_u64),
            headers: vec![("User-Agent", UA.to_owned()), ("Referer", format!("{ORIGIN}/"))],
        })
    }

    async fn ensure_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        let name = check_name(name)?;
        let folders = self.list_all(parent_fid, true).await?;
        if let Some(folder) = folders.into_iter().find(|f| f.is_dir && f.name == name) {
            return Ok(folder.fid);
        }
        Ok(self.create_folder(parent_fid, name).await?.fid)
    }

    async fn upload(&self, parent_fid: &str, name: &str, src: &Path, ctx: UploadCtx) -> Result<()> {
        let name = check_name(name)?;
        let size = tokio::fs::metadata(src).await?.len();
        // 先算整文件 SHA-256，服务端已有同内容文件时直接秒传
        let hash = sha256_file(src, &ctx).await?;
        let part_size: u64 = if size > 30 * 1024 * 1024 * 1024 { 512 * 1024 * 1024 } else { 100 * 1024 * 1024 };
        let count = size.div_ceil(part_size).max(1);
        let parts: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "partNumber": i + 1,
                    "partSize": (size - i * part_size).min(part_size),
                    "parallelHashCtx": { "partOffset": i * part_size },
                })
            })
            .collect();
        let body = json!({
            "contentHash": hash,
            "contentHashAlgorithm": "SHA256",
            "contentType": "application/octet-stream",
            "parallelUpload": false,
            "partInfos": &parts[..parts.len().min(PARTS_PER_BATCH)],
            "size": size,
            "parentFileId": parent_fid,
            "name": name,
            "type": "file",
            "fileRenameMode": "auto_rename",
        });
        let created = self.post(&format!("{API}/file/create"), &body, false).await?;
        (ctx.checkpoint)(None);
        if created.get("exist").and_then(Value::as_bool) == Some(true) {
            return Err(AppError::Invalid("目标目录已有同名文件".into()));
        }
        let file_id = created.get("fileId").and_then(Value::as_str).filter(|f| !f.is_empty())
            .ok_or_else(|| AppError::Api("移动云盘没有创建上传任务".into()))?
            .to_owned();
        if created.get("rapidUpload").and_then(Value::as_bool) == Some(true) {
            (ctx.progress)(UploadProgress::Uploading(size));
            return Ok(());
        }
        let upload_id = created.get("uploadId").and_then(Value::as_str).filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("移动云盘没有返回上传任务 ID".into()))?
            .to_owned();
        (ctx.progress)(UploadProgress::Uploading(0));
        self.upload_parts(src, &file_id, &upload_id, created, &parts, &ctx).await?;
        let body = json!({ "contentHash": hash, "contentHashAlgorithm": "SHA256", "fileId": file_id, "uploadId": upload_id });
        self.post(&format!("{API}/file/complete"), &body, false).await?;
        (ctx.progress)(UploadProgress::Uploading(size));
        Ok(())
    }

    /// 提取码由服务端生成，不支持自定义
    async fn share(&self, fids: &[String], options: &ShareOptions) -> Result<ShareLink> {
        if fids.is_empty() {
            return Err(AppError::Invalid("请选择要分享的文件".into()));
        }
        if self.cookie.is_empty() {
            return Err(AppError::Invalid("创建分享需要完整的 Cookie，请重新添加账号时粘贴整行 Cookie".into()));
        }
        let period = match options.expire_days {
            None => None,
            Some(days @ (1 | 7 | 30)) => Some(days),
            Some(days) => return Err(AppError::Invalid(format!("移动云盘的有效期只能是 1、7、30 天或永久（{days} 天不支持）"))),
        };
        // 文件放 coIDLst，文件夹放 caIDLst
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for fid in fids {
            if self.file_type(fid).await? { folders.push(fid) } else { files.push(fid) }
        }
        let mut request = json!({
            "subLinkType": 0,
            "encrypt": 1,
            "coIDLst": files,
            "caIDLst": folders,
            "pubType": 1,
            "dedicatedName": "",
            "periodUnit": 1,
            "viewerLst": [],
            "extInfo": { "isWatermark": 0, "shareChannel": "3001" },
            "commonAccountInfo": { "account": self.account, "accountType": 1 },
        });
        if let Some(days) = period {
            request["period"] = json!(days);
        }
        let data = self.post(SHARE_URL, &json!({ "getOutLinkReq": request }), true).await?;
        let set = data.pointer("/getOutLinkRes/getOutLinkResSet/0").cloned().unwrap_or(Value::Null);
        let url = set.get("linkUrl").and_then(Value::as_str).filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("移动云盘没有返回分享链接".into()))?;
        let password = set.get("passwd").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned);
        let expires_at = period.map(|days| {
            (chrono::Local::now() + chrono::Duration::days(i64::from(days))).format(TIME_FORMAT).to_string()
        });
        let warning = options
            .password
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|_| "移动云盘不支持自定义提取码，已使用系统生成的提取码".to_owned());
        Ok(ShareLink { url: url.to_owned(), password, expires_at, warning })
    }

    async fn move_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.run_task("/file/batchMove", json!({ "fileIds": fids, "toParentFileId": target_fid }), "移动").await
    }

    async fn copy_files(&self, fids: &[String], target_fid: &str) -> Result<()> {
        self.run_task("/file/batchCopy", json!({ "fileIds": fids, "toParentFileId": target_fid }), "复制").await
    }

    async fn list_trash(&self) -> Result<Vec<DriveFile>> {
        Err(AppError::Unsupported("移动云盘回收站"))
    }

    async fn restore(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("移动云盘回收站"))
    }

    async fn delete_forever(&self, _fids: &[String]) -> Result<()> {
        Err(AppError::Unsupported("移动云盘回收站"))
    }

    async fn empty_trash(&self) -> Result<()> {
        Err(AppError::Unsupported("移动云盘回收站"))
    }

    async fn open_share(&self, share_id: &str, code: Option<&str>) -> Result<OpenedShare> {
        let code = code.unwrap_or_default().trim().to_owned();
        let (session, fallback_title) = match share_id.strip_prefix(C139_KOULING) {
            // 口令要先换成正式分享，口令查询会顺带返回提取码
            Some(kouling) => self.resolve_kouling(kouling, &code).await?,
            None => {
                // 没给提取码时先问服务端要，139 会明文返回
                let code = if code.is_empty() { self.share_code(share_id).await.unwrap_or_default() } else { code };
                (ShareSession { link_id: share_id.to_owned(), code }, String::new())
            }
        };
        // 先列一次根目录，顺带校验提取码
        let (_, title) = self.share_dir(&session, "root").await?;
        let title = title.or(Some(fallback_title).filter(|t| !t.is_empty())).unwrap_or_else(|| session.link_id.clone());
        Ok(OpenedShare { title, session: serde_json::to_string(&session)?, root: "root".to_owned() })
    }

    async fn list_share(&self, session: &str, dir: &str) -> Result<Vec<DriveFile>> {
        let s: ShareSession = share_session(session)?;
        Ok(self.share_dir(&s, dir).await?.0)
    }

    /// 转存是异步任务：提交后轮询到完成
    async fn save_share(&self, session: &str, fids: &[String], target_fid: &str) -> Result<()> {
        let s: ShareSession = share_session(session)?;
        // 文件和文件夹分两个列表，文件 ID 前面要加 /
        let (files, folders): (Vec<&String>, Vec<&String>) = fids.iter().partition(|f| f.starts_with(SHARE_FILE));
        let files: Vec<String> =
            files.iter().map(|f| format!("/{}", f.strip_prefix(SHARE_FILE).unwrap_or_default())).collect();
        let account = json!({ "account": self.account, "accountType": 1 });
        let request = json!({
            "createOuterLinkBatchOprTaskReq": {
                "msisdn": self.account,
                "ownerAccount": "",
                "taskType": 1,
                "taskInfo": {
                    "contentInfoList": files,
                    "catalogInfoList": folders,
                    "newCatalogID": target_fid,
                    "linkID": s.link_id,
                    // 和官方客户端一致的固定值
                    "newCatalogName": "手机图片",
                    "needPassword": true,
                },
                "linkID": s.link_id,
                "needPassword": true,
            },
            "commonAccountInfo": account.clone(),
        });
        let data = self.share_post("IBatchOprTask/createOuterLinkBatchOprTask", &request, true).await?;
        let task_id = data
            .get("taskID")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| AppError::Api("移动云盘没有返回转存任务".into()))?
            .to_owned();
        let query = json!({
            "queryBatchOprTaskDetailReq": { "taskID": task_id, "msisdn": self.account, "commonAccountInfo": account },
        });
        for _ in 0..TRANSFER_MAX_POLLS {
            tokio::time::sleep(TASK_POLL).await;
            let data = self.share_post("IBatchOprTask/queryBatchOprTaskDetail", &query, true).await?;
            let progress = data.pointer("/batchOprTask/progress").and_then(as_u64).unwrap_or(0);
            let status = data.pointer("/batchOprTask/taskStatus").and_then(as_u64).unwrap_or(0);
            if progress >= 100 && status == 2 {
                return Ok(());
            }
        }
        Err(AppError::Api("移动云盘转存仍在处理中，请稍后到网盘里查看".into()))
    }

    async fn share_download_link(&self, session: &str, fid: &str) -> Result<ShareDownload> {
        let s: ShareSession = share_session(session)?;
        let co_id = fid.strip_prefix(SHARE_FILE).unwrap_or(fid);
        let request = json!({
            "account": self.account,
            "linkID": s.link_id,
            "coIDLst": { "item": [co_id] },
            "commonAccountInfo": { "account": self.account, "accountType": 1 },
        });
        let data = self.share_post("IOutLink/dlFromOutLinkV3", &json!({ "dlFromOutLinkReqV3": request }), true).await?;
        let url = data.get("redrUrl").and_then(Value::as_str).filter(|u| !u.is_empty())
            .ok_or_else(|| AppError::Api("没有拿到下载地址".into()))?;
        public_url(url)?;
        let link = DownloadLink {
            url: url.to_owned(),
            size: data.get("coSize").or_else(|| data.get("size")).and_then(as_u64),
            headers: vec![("User-Agent", UA.to_owned()), ("Referer", format!("{ORIGIN}/"))],
        };
        Ok(ShareDownload { link, cleanup: None })
    }
}

#[derive(Serialize, Deserialize)]
struct ShareSession {
    link_id: String,
    /// 提取码，没有时为空串
    code: String,
}

fn share_time(item: &Value) -> Option<String> {
    let raw = item.get("udTime").or_else(|| item.get("ctTime")).and_then(Value::as_str)?;
    // 形如 20240102030405
    let time = chrono::NaiveDateTime::parse_from_str(raw, "%Y%m%d%H%M%S").ok()?;
    Some(time.format(TIME_FORMAT).to_string())
}

/// 分享接口（JSON）的请求和响应：AES-128，所有账号共用一把密钥
fn share_encrypt(plain: &str) -> String {
    let aes = aes::Aes128::new(GenericArray::from_slice(SHARE_AES_KEY));
    cbc_encrypt(|block| aes.encrypt_block(GenericArray::from_mut_slice(&mut block[..])), plain.as_bytes())
}

fn share_decrypt(text: &str) -> Option<Vec<u8>> {
    let aes = aes::Aes128::new(GenericArray::from_slice(SHARE_AES_KEY));
    cbc_decrypt(|block| aes.decrypt_block(GenericArray::from_mut_slice(&mut block[..])), text)
}

/// 口令接口（XML）的请求和响应：App 里的 AES-192 密钥，不能和分享接口的混用
fn kouling_encrypt(plain: &str) -> String {
    let aes = aes::Aes192::new(GenericArray::from_slice(KOULING_AES_KEY));
    cbc_encrypt(|block| aes.encrypt_block(GenericArray::from_mut_slice(&mut block[..])), plain.as_bytes())
}

fn kouling_decrypt(text: &str) -> Option<Vec<u8>> {
    let aes = aes::Aes192::new(GenericArray::from_slice(KOULING_AES_KEY));
    cbc_decrypt(|block| aes.decrypt_block(GenericArray::from_mut_slice(&mut block[..])), text)
}

/// base64(IV ‖ CBC(PKCS#7 填充后的明文))，IV 随机；encrypt 负责单个分组的 AES 加密
fn cbc_encrypt(encrypt: impl Fn(&mut [u8; 16]), plain: &[u8]) -> String {
    let iv: [u8; 16] = *uuid::Uuid::new_v4().as_bytes();
    let mut data = plain.to_vec();
    let pad = 16 - data.len() % 16;
    data.extend(std::iter::repeat_n(pad as u8, pad));
    let mut out = iv.to_vec();
    let mut prev = iv;
    for chunk in data.chunks(16) {
        let mut block = [0u8; 16];
        for (i, b) in block.iter_mut().enumerate() {
            *b = chunk[i] ^ prev[i];
        }
        encrypt(&mut block);
        prev = block;
        out.extend_from_slice(&block);
    }
    base64::engine::general_purpose::STANDARD.encode(out)
}

/// cbc_encrypt 的逆过程；解出来是 gzip 时顺带解压
fn cbc_decrypt(decrypt: impl Fn(&mut [u8; 16]), text: &str) -> Option<Vec<u8>> {
    let raw = base64::engine::general_purpose::STANDARD.decode(text.trim()).ok()?;
    if raw.len() < 32 || raw.len() % 16 != 0 {
        return None;
    }
    let mut prev: [u8; 16] = raw[..16].try_into().ok()?;
    let mut plain = Vec::with_capacity(raw.len() - 16);
    for chunk in raw[16..].chunks(16) {
        let mut block: [u8; 16] = chunk.try_into().ok()?;
        decrypt(&mut block);
        plain.extend(block.iter().zip(prev).map(|(b, p)| b ^ p));
        prev.copy_from_slice(chunk);
    }
    let pad = usize::from(*plain.last()?);
    if pad == 0 || pad > 16 || plain.len() < pad || !plain[plain.len() - pad..].iter().all(|&b| usize::from(b) == pad) {
        return None;
    }
    plain.truncate(plain.len() - pad);
    if !plain.starts_with(&[0x1f, 0x8b]) {
        return Some(plain);
    }
    let mut unzipped = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(plain.as_slice()), &mut unzipped).ok()?;
    Some(unzipped)
}

/// 口令接口 XML 响应里有用的部分：根元素上的结果码，以及 parent 元素下各直接子元素的文本
#[derive(Default)]
struct XmlReply {
    code: String,
    desc: String,
    fields: std::collections::HashMap<String, String>,
}

impl XmlReply {
    fn field(&self, key: &str) -> String {
        self.fields.get(key).cloned().unwrap_or_default()
    }

    fn check(&self) -> Result<()> {
        match self.code.as_str() {
            "" | "0" => Ok(()),
            "9188" => Err(AppError::Invalid("提取码不正确".into())),
            code => {
                let desc = if self.desc.is_empty() { "口令查询失败" } else { self.desc.as_str() };
                Err(AppError::Api(format!("移动云盘口令：{desc}（{code}）")))
            }
        }
    }
}

/// 只取第一个 parent 元素；XML 格式不对时返回 None
fn parse_reply(xml: &str, parent: &str) -> Option<XmlReply> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut reply = XmlReply::default();
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut parent_depth: Option<usize> = None;
    let root_attrs = |e: &quick_xml::events::BytesStart, reply: &mut XmlReply| {
        for attr in e.attributes().flatten() {
            let value = attr.unescape_value().map(|v| v.into_owned()).unwrap_or_default();
            match attr.key.local_name().as_ref() {
                b"resultCode" => reply.code = value,
                b"desc" => reply.desc = value,
                _ => {}
            }
        }
    };
    let mut field: Option<String> = None;
    let mut finished = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                if stack.is_empty() {
                    root_attrs(&e, &mut reply);
                }
                let name = e.local_name().as_ref().to_vec();
                stack.push(name.clone());
                let depth = stack.len();
                match parent_depth {
                    None if !finished && name == parent.as_bytes() => parent_depth = Some(depth),
                    Some(p) if depth == p + 1 => field = Some(String::from_utf8_lossy(&name).into_owned()),
                    _ => {}
                }
            }
            Event::Empty(e) => {
                if stack.is_empty() {
                    root_attrs(&e, &mut reply);
                }
            }
            Event::Text(text) => {
                if let Some(key) = &field {
                    let text = text.unescape().ok()?;
                    reply.fields.entry(key.clone()).or_default().push_str(&text);
                }
            }
            Event::CData(text) => {
                if let Some(key) = &field {
                    let text = String::from_utf8_lossy(&text.into_inner()).into_owned();
                    reply.fields.entry(key.clone()).or_default().push_str(&text);
                }
            }
            Event::End(_) => {
                let depth = stack.len();
                match parent_depth {
                    Some(p) if depth == p => {
                        parent_depth = None;
                        finished = true;
                    }
                    Some(p) if depth == p + 1 => field = None,
                    _ => {}
                }
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Some(reply)
}

fn xml_text(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn xml_cdata(value: &str) -> String {
    format!("<![CDATA[{}]]>", value.replace("]]>", "]]]]><![CDATA[>"))
}

fn to_file(item: &Value) -> Option<DriveFile> {
    let fid = item.get("fileId").and_then(Value::as_str).filter(|f| !f.is_empty())?;
    let name = item.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())?;
    let is_dir = item.get("type").and_then(Value::as_str) == Some("folder");
    Some(DriveFile {
        fid: fid.to_owned(),
        name: name.to_owned(),
        is_dir,
        size: if is_dir { None } else { item.get("size").and_then(as_u64) },
        time: item.get("updatedAt").and_then(Value::as_str).and_then(format_time),
    })
}

/// 数字字段有时是字符串
fn as_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn check_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(AppError::Invalid("名称不能为空，也不能包含 / 或 \\".into()));
    }
    Ok(name)
}

fn md5_hex(data: &[u8]) -> String {
    hex::encode(Md5::digest(data))
}

/// mcloud-sign：encodeURIComponent(body) 的字符升序排列 → base64 → md5，拼上 md5(ts:rand) 再 md5，转大写
fn cal_sign(body: &str, ts: &str, rand: &str) -> String {
    let encoded = utf8_percent_encode(body, URI_COMPONENT).to_string();
    let mut chars: Vec<char> = encoded.chars().collect();
    chars.sort_unstable();
    let sorted: String = chars.into_iter().collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(sorted);
    let combined = md5_hex(b64.as_bytes()) + &md5_hex(format!("{ts}:{rand}").as_bytes());
    md5_hex(combined.as_bytes()).to_uppercase()
}

fn sign_header(body: &str) -> String {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let rand: String = uuid::Uuid::new_v4().simple().to_string().chars().take(16).collect();
    let sign = cal_sign(body, &ts, &rand);
    format!("{ts},{rand},{sign}")
}

fn cookie_value(cookie: &str, key: &str) -> Option<String> {
    cookie.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == key && !v.is_empty()).then(|| percent_decode_str(v).decode_utf8_lossy().into_owned())
    })
}

/// 接受整串 Cookie，或直接粘贴的 "Basic xxx"
fn authorization_from(raw: &str) -> Option<String> {
    let value = if raw.starts_with("Basic ") { raw.to_owned() } else { cookie_value(raw, "authorization")? };
    let value = value.trim();
    let token = value.strip_prefix("Basic").map(str::trim).unwrap_or(value);
    (!token.is_empty()).then(|| format!("Basic {token}"))
}

/// authorization = "Basic base64(pc:账号:token)"
fn account_from(authorization: &str) -> Option<String> {
    let token = authorization.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(token).ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    decoded.split(':').nth(1).filter(|a| !a.is_empty()).map(str::to_owned)
}

async fn sha256_file(src: &Path, ctx: &UploadCtx) -> Result<String> {
    let mut file = tokio::fs::File::open(src).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut read_total = 0u64;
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
        (ctx.progress)(UploadProgress::Hashing(read_total));
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials() {
        // base64("pc:13800138000:tok")
        let token = base64::engine::general_purpose::STANDARD.encode("pc:13800138000:tok");
        let cookie = format!("a=1; authorization=Basic%20{token}; skey=sk1");
        let auth = authorization_from(&cookie).unwrap();
        assert_eq!(auth, format!("Basic {token}"));
        assert_eq!(account_from(&auth).as_deref(), Some("13800138000"));
        assert_eq!(cookie_value(&cookie, "skey").as_deref(), Some("sk1"));
        assert_eq!(authorization_from(&format!("Basic {token}")).unwrap(), auth);
        assert!(authorization_from("a=1; b=2").is_none());
    }

    #[test]
    fn share_crypto_roundtrip() {
        let plain = r#"{"getOutLinkInfoReq":{"linkID":"abc","passwd":"中文"}}"#;
        let encrypted = share_encrypt(plain);
        assert_ne!(encrypted, share_encrypt(plain), "IV 应该每次随机");
        assert_eq!(share_decrypt(&encrypted).unwrap(), plain.as_bytes());
        assert!(share_decrypt("not base64").is_none());
        assert_eq!(share_time(&json!({ "udTime": "20240102030405" })).as_deref(), Some("2024-01-02 03:04"));
    }

    #[test]
    fn kouling_xml() {
        let xml = r#"<?xml version="1.0"?><result resultCode="0" desc=""><getOutLinkGeneralRes><outLink><url>https://yun.139.com/shareweb/#/w/i/2qjR6</url><linkID>2qjR6</linkID><passwd><![CDATA[ab12]]></passwd><lkName>照片 &amp; 视频</lkName></outLink></getOutLinkGeneralRes></result>"#;
        let reply = parse_reply(xml, "outLink").unwrap();
        assert!(reply.check().is_ok());
        assert_eq!(reply.field("linkID"), "2qjR6");
        assert_eq!(reply.field("passwd"), "ab12");
        assert_eq!(reply.field("lkName"), "照片 & 视频");
        let failed = parse_reply(r#"<result resultCode="9188" desc="bad"/>"#, "outLink").unwrap();
        assert!(matches!(failed.check(), Err(AppError::Invalid(_))));
        let plain = "<a>中文</a>";
        assert_eq!(kouling_decrypt(&kouling_encrypt(plain)).unwrap(), plain.as_bytes());
        assert!(share_decrypt(&kouling_encrypt(plain)).is_none_or(|p| p != plain.as_bytes()));
        assert_eq!(xml_cdata("a]]>b"), "<![CDATA[a]]]]><![CDATA[>b]]>");
        assert_eq!(xml_text("<a&'\">"), "&lt;a&amp;&apos;&quot;&gt;");
    }

    #[test]
    fn sign_is_stable() {
        let body = r#"{"fileId":"中文 a~*"}"#;
        let a = cal_sign(body, "2026-01-01 00:00:00", "abcdefghijklmnop");
        assert_eq!(a, cal_sign(body, "2026-01-01 00:00:00", "abcdefghijklmnop"));
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
        assert_ne!(a, cal_sign(body, "2026-01-01 00:00:01", "abcdefghijklmnop"));
        let header = sign_header(body);
        assert_eq!(header.split(',').count(), 3);
    }
}
