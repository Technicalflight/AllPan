//! WebDAV（/dav）：能直接挂到 rclone、RaiDrive、播放器和系统资源管理器上。
//! 支持 OPTIONS、PROPFIND、GET、HEAD、PUT、MKCOL、DELETE、MOVE、COPY；
//! LOCK / UNLOCK、PROPPATCH 只做应答（Windows 和 macOS 的资源管理器不支持它们就不肯写入）。

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use chrono::{Local, NaiveDateTime, TimeZone};
use percent_encoding::{percent_decode_str, utf8_percent_encode};
use uuid::Uuid;

use super::{mime_for, segments, Hub, HubError, HubResult, Item, Op, Role, SEGMENT};
use crate::drive::ShareOptions;
use crate::error::AppError;

const PREFIX: &str = "/dav";
const ALLOW: &str = "OPTIONS, PROPFIND, PROPPATCH, GET, HEAD, POST, PUT, MKCOL, DELETE, MOVE, COPY, LOCK, UNLOCK";
/// 浏览器页面 POST 的 JSON 请求体上限
const ACTION_BODY_LIMIT: usize = 64 * 1024;

pub(super) async fn handle(State(hub): State<Arc<Hub>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = decode_path(parts.uri.path());
    // 鉴权层放进来的；拿不到按只读处理
    let role = parts.extensions.get::<Role>().copied().unwrap_or(Role::Reader);
    let result = match parts.method.as_str() {
        "OPTIONS" => Ok(options()),
        "PROPFIND" => propfind(&hub, &path, &parts.headers).await,
        "PROPPATCH" => Ok(proppatch(&path)),
        "GET" => get(&hub, &path, &parts.uri, &parts.headers, role).await,
        // 浏览器页面的分享、直链（只有管理员能走到这里，见 needs_admin）
        "POST" => post_action(&hub, &path, &parts.uri, body).await,
        "HEAD" => hub.download(&path, &parts.headers, true, false).await,
        "PUT" => put(&hub, &path, body).await,
        "MKCOL" => mkcol(&hub, &path).await,
        "DELETE" => hub.delete(std::slice::from_ref(&path)).await.map(|()| status(StatusCode::NO_CONTENT)),
        "MOVE" => relocate(&hub, &path, &parts.headers, Op::Move).await,
        "COPY" => relocate(&hub, &path, &parts.headers, Op::Copy).await,
        "LOCK" => Ok(lock(&path, &parts.headers)),
        "UNLOCK" => Ok(status(StatusCode::NO_CONTENT)),
        _ => Err(HubError::new(StatusCode::METHOD_NOT_ALLOWED, format!("不支持 {}", parts.method))),
    };
    match result {
        Ok(response) => response,
        Err(e) => {
            // WebDAV 客户端只看状态码，正文给人看，用纯文本
            let mut response = (e.status, e.message).into_response();
            if parts.method == Method::OPTIONS || e.status == StatusCode::METHOD_NOT_ALLOWED {
                response.headers_mut().insert(header::ALLOW, HeaderValue::from_static(ALLOW));
            }
            response
        }
    }
}

/// "/dav/%E9%98%BF/a.txt" → "/阿/a.txt"
fn decode_path(raw: &str) -> String {
    let rest = raw.strip_prefix(PREFIX).unwrap_or(raw);
    let decoded = percent_decode_str(rest).decode_utf8_lossy();
    if decoded.is_empty() {
        "/".into()
    } else {
        decoded.into_owned()
    }
}

fn href(path: &str, is_dir: bool) -> String {
    let segs = segments(path).unwrap_or_default();
    let mut out = String::from(PREFIX);
    for seg in &segs {
        out.push('/');
        out.extend(utf8_percent_encode(seg, SEGMENT));
    }
    if is_dir || segs.is_empty() {
        out.push('/');
    }
    out
}

fn status(code: StatusCode) -> Response {
    code.into_response()
}

fn options() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("DAV", "1, 2")
        .header("MS-Author-Via", "DAV")
        .header(header::ALLOW, ALLOW)
        .header(header::CONTENT_LENGTH, 0)
        .body(Body::empty())
        .unwrap_or_else(|_| status(StatusCode::OK))
}

fn multistatus(body: String) -> Response {
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body))
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// "YYYY-MM-DD HH:mm"（本地时间）转成 HTTP 日期
fn http_date(local: &str) -> Option<String> {
    let naive = NaiveDateTime::parse_from_str(local, "%Y-%m-%d %H:%M").ok()?;
    let time = Local.from_local_datetime(&naive).earliest()?;
    Some(time.to_utc().format("%a, %d %b %Y %H:%M:%S GMT").to_string())
}

fn prop_xml(item: &Item) -> String {
    let mut props = format!("<D:displayname>{}</D:displayname>", escape(&item.name));
    if item.is_dir {
        props.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
    } else {
        props.push_str("<D:resourcetype/>");
        props.push_str(&format!("<D:getcontentlength>{}</D:getcontentlength>", item.size.unwrap_or(0)));
        props.push_str(&format!("<D:getcontenttype>{}</D:getcontenttype>", escape(mime_for(&item.name))));
    }
    if let Some(date) = item.modified.as_deref().and_then(http_date) {
        props.push_str(&format!("<D:getlastmodified>{date}</D:getlastmodified>"));
    }
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop>{props}</D:prop>\
         <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        escape(&href(&item.path, item.is_dir)),
    )
}

async fn propfind(hub: &Hub, path: &str, headers: &HeaderMap) -> HubResult<Response> {
    let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("1").trim().to_owned();
    let item = hub.stat(path).await?;
    let mut body = String::from(r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#);
    body.push_str(&prop_xml(&item));
    // infinity 按 1 处理：整盘递归列一遍代价太大
    if item.is_dir && depth != "0" {
        for child in hub.list_dir(path).await? {
            body.push_str(&prop_xml(&child));
        }
    }
    body.push_str("</D:multistatus>");
    Ok(multistatus(body))
}

/// 不保存任何属性，但照常回成功，否则 Windows 复制文件时会报错
fn proppatch(path: &str) -> Response {
    multistatus(format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>{}</D:href><D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#,
        escape(&href(path, false)),
    ))
}

/// 假锁：不真的加锁，只给一个锁令牌让客户端继续
fn lock(path: &str, headers: &HeaderMap) -> Response {
    let token = format!("opaquelocktoken:{}", Uuid::new_v4());
    let timeout = headers.get("Timeout").and_then(|v| v.to_str().ok()).unwrap_or("Second-3600").to_owned();
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:prop xmlns:D="DAV:"><D:lockdiscovery><D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth><D:timeout>{}</D:timeout><D:locktoken><D:href>{token}</D:href></D:locktoken><D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock></D:lockdiscovery></D:prop>"#,
        escape(&timeout),
        escape(&href(path, false)),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .header("Lock-Token", format!("<{token}>"))
        .body(Body::from(body))
        .unwrap_or_else(|_| status(StatusCode::OK))
}

fn query(uri: &Uri) -> HashMap<String, String> {
    Query::<HashMap<String, String>>::try_from_uri(uri).map(|Query(q)| q).unwrap_or_default()
}

/// 文件照常下载（带 ?download 时存成附件）；文件夹给一个网页列表，方便直接用浏览器打开 /dav。
/// 管理员能看到所有操作按钮，只读密钥只有浏览和下载
async fn get(hub: &Hub, path: &str, uri: &Uri, headers: &HeaderMap, role: Role) -> HubResult<Response> {
    let item = hub.stat(path).await?;
    if !item.is_dir {
        let attachment = query(uri).contains_key("download");
        return hub.download(path, headers, false, attachment).await;
    }
    let admin = role == Role::Admin;
    let root = item.path == "/";
    // 根目录里是网盘文件夹，不能删、改名、移动
    let editable = admin && !root;
    let title = if root { "AllPan 集中盘".to_owned() } else { item.path.clone() };
    let mut rows = String::new();
    if !root {
        let parent = super::split_parent(&item.path).map(|(p, _)| p).unwrap_or_else(|_| "/".into());
        rows.push_str(&format!(
            r#"<tr><td></td><td><a href="{}">../</a></td><td></td><td></td><td></td></tr>"#,
            escape(&href(&parent, true)),
        ));
    }
    for child in hub.list_dir(path).await? {
        let link = escape(&href(&child.path, child.is_dir));
        let label = if child.is_dir { format!("{}/", child.name) } else { child.name.clone() };
        let size = if child.is_dir { String::new() } else { child.size.map(human_size).unwrap_or_default() };
        let name = escape(&child.name);
        let data = format!(r#"data-href="{link}" data-name="{name}" data-folder="{}""#, child.is_dir);
        let button = |act: &str, text: &str| format!(r#"<button data-act="{act}" {data}>{text}</button>"#);
        let mut actions = String::new();
        if !child.is_dir {
            actions.push_str(&format!(r#"<a class="btn" href="{link}?download=1">下载</a>"#));
        }
        if editable {
            actions.push_str(&button("share", "分享"));
            if !child.is_dir {
                actions.push_str(&button("link", "直链"));
            }
            for (act, text) in [("rename", "重命名"), ("move", "移动"), ("copy", "复制"), ("delete", "删除")] {
                actions.push_str(&button(act, text));
            }
        }
        let pick = if editable {
            format!(r#"<input type="checkbox" class="pick" {data} aria-label="选择">"#)
        } else {
            String::new()
        };
        rows.push_str(&format!(
            r#"<tr><td>{pick}</td><td><a href="{link}" data-name="{name}">{}</a></td><td class="n">{size}</td><td>{}</td><td class="a">{actions}</td></tr>"#,
            escape(&label),
            escape(child.modified.as_deref().unwrap_or_default()),
        ));
    }
    let mut page = String::from(r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>"#);
    page.push_str(&escape(&title));
    page.push_str("</title><style>");
    page.push_str(PAGE_STYLE);
    page.push_str("</style></head><body><h1>");
    page.push_str(&escape(&title));
    page.push_str(if admin { r#" <span class="role">管理员</span>"# } else { r#" <span class="role ro">只读</span>"# });
    page.push_str("</h1><div class=\"bar\">");
    if editable {
        page.push_str(r#"<button id="mkdir">新建文件夹</button>"#);
    }
    if admin {
        page.push_str(r#"<label class="up">上传文件<input id="files" type="file" multiple hidden></label>"#);
    }
    if editable {
        page.push_str(r#"<button id="share-sel">分享选中</button><button id="move-sel">移动选中</button><button id="remove">删除选中</button>"#);
    }
    page.push_str(r#"<span id="msg"></span></div>"#);
    if !admin {
        page.push_str(r#"<p class="tip">当前用的是只读密钥：只能浏览和下载。需要修改请用管理员密钥登录。</p>"#);
    } else if root {
        page.push_str(r#"<p class="tip">在根目录上传的文件会按负载均衡策略自动放进某个网盘；新建文件夹、分享、移动、删除、重命名请先进入网盘文件夹。</p>"#);
    }
    page.push_str("<table><thead><tr><th>");
    if editable {
        page.push_str(r#"<input type="checkbox" id="all" aria-label="全选">"#);
    }
    page.push_str("</th><th>名称</th><th class=\"n\">大小</th><th>修改时间</th><th></th></tr></thead><tbody>");
    page.push_str(&rows);
    page.push_str("</tbody></table><script>");
    page.push_str(PAGE_SCRIPT);
    page.push_str("</script></body></html>");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(page))
        .map_err(|e| HubError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// 浏览器页面的分享（?action=share，请求体是 {expireDays, password}）和直链（?action=link）
async fn post_action(hub: &Hub, path: &str, uri: &Uri, body: Body) -> HubResult<Response> {
    let action = query(uri).remove("action").unwrap_or_default();
    let bytes = axum::body::to_bytes(body, ACTION_BODY_LIMIT)
        .await
        .map_err(|e| HubError::bad(format!("读取请求失败：{e}")))?;
    let input: Value =
        if bytes.is_empty() { json!({}) } else { serde_json::from_slice(&bytes).map_err(|_| HubError::bad("请求体不是 JSON"))? };
    let data = match action.as_str() {
        "share" => {
            let options: ShareOptions =
                serde_json::from_value(input).map_err(|_| HubError::bad("分享参数格式不对"))?;
            let link = hub.share(&[path.to_owned()], options).await?;
            serde_json::to_value(link).map_err(AppError::from)?
        }
        "link" => hub.link(path).await?,
        _ => return Err(HubError::bad("未知操作")),
    };
    Ok(Json(json!({ "code": 200, "data": data })).into_response())
}

pub(super) fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

const PAGE_STYLE: &str = r#"
body{font:14px system-ui,sans-serif;margin:2rem;color:#222}
h1{font-size:16px;font-weight:600;word-break:break-all}
.bar{display:flex;flex-wrap:wrap;gap:8px;align-items:center;margin:12px 0}
button,.up{font:inherit;font-size:13px;padding:4px 10px;border:1px solid #d0d0d0;border-radius:6px;background:#fff;color:#222;cursor:pointer}
button:hover,.up:hover{background:#f3f4f6}
.a{display:flex;gap:4px;justify-content:flex-end}
.a button,.btn{padding:2px 8px;font-size:12px}
.btn{border:1px solid #d0d0d0;border-radius:6px;color:inherit}.btn:hover{background:#f3f4f6;text-decoration:none}
.role{font-size:11px;font-weight:500;padding:2px 6px;border-radius:4px;background:#dbeafe;color:#1d4ed8;vertical-align:middle}
.role.ro{background:#f3f4f6;color:#555}
#msg{color:#666;font-size:13px}#msg.bad{color:#dc2626}
.tip{color:#666;font-size:13px}
table{border-collapse:collapse;width:100%;max-width:1040px}
th{text-align:left;font-weight:500;color:#666;font-size:12px;padding:6px 10px;border-bottom:1px solid #ddd}
td{padding:6px 10px;border-bottom:1px solid #eee;white-space:nowrap}
td:nth-child(2){white-space:normal;word-break:break-all;width:100%}
.n{text-align:right;color:#666}
a{color:#2563eb;text-decoration:none}a:hover{text-decoration:underline}
body.busy{cursor:progress}body.busy button,body.busy .up{pointer-events:none;opacity:.5}
@media (prefers-color-scheme:dark){body{background:#111;color:#ddd}button,.up{background:#1e1e1e;color:#ddd;border-color:#444}button:hover,.up:hover{background:#2a2a2a}th,td{border-color:#333}a{color:#60a5fa}}
"#;

/// 浏览器页面的增删改直接用 WebDAV 方法（MKCOL、PUT、MOVE、DELETE）发回本服务，
/// 同源请求浏览器会自动带上登录时填的账号密码
const PAGE_SCRIPT: &str = r#"
(() => {
  const base = location.pathname.endsWith('/') ? location.pathname : location.pathname + '/';
  const msg = document.getElementById('msg');
  const say = (text, bad) => { msg.textContent = text; msg.className = bad ? 'bad' : ''; };
  const names = new Set([...document.querySelectorAll('a[data-name]')].map(a => a.dataset.name));
  const invalid = n => !n || n === '.' || n === '..' || /[\/\\]/.test(n);
  async function call(method, url, headers, body) {
    const res = await fetch(url, { method, headers, body, credentials: 'same-origin' });
    if (!res.ok) {
      const text = await res.text().catch(() => '');
      throw new Error(text || ('HTTP ' + res.status));
    }
  }
  async function run(label, task) {
    document.body.classList.add('busy');
    say(label + '…');
    try {
      await task();
      say(label + '完成');
      setTimeout(() => location.reload(), 300);
    } catch (e) {
      say(label + '失败：' + e.message, true);
    } finally {
      document.body.classList.remove('busy');
    }
  }
  const mkdir = document.getElementById('mkdir');
  if (mkdir) mkdir.onclick = () => {
    const name = (prompt('新文件夹名称') || '').trim();
    if (!name) return;
    if (invalid(name)) return say('名称不能为空，也不能包含 / 或 \\', true);
    if (names.has(name)) return say('已存在同名文件或文件夹', true);
    run('新建文件夹', () => call('MKCOL', base + encodeURIComponent(name) + '/'));
  };
  const files = document.getElementById('files');
  if (files) files.onchange = e => {
    const files = [...e.target.files];
    e.target.value = '';
    if (!files.length) return;
    const dup = files.filter(f => names.has(f.name)).map(f => f.name);
    if (dup.length && !confirm('以下文件已存在，将被覆盖：\n' + dup.join('\n'))) return;
    const empty = files.filter(f => f.size === 0).map(f => f.name);
    run('上传', async () => {
      for (let i = 0; i < files.length; i++) {
        const f = files[i];
        if (f.size === 0) continue;
        say('正在上传 ' + (i + 1) + '/' + files.length + '：' + f.name + '（要等传到网盘才算完成）');
        await call('PUT', base + encodeURIComponent(f.name), {}, f);
      }
      if (empty.length) alert('网盘不接受空文件，已跳过：\n' + empty.join('\n'));
    });
  };
  document.querySelectorAll('button[data-act]').forEach(btn => btn.onclick = () => {
    const { act, href, name, folder } = btn.dataset;
    if (act === 'share') return share([href], name);
    if (act === 'link') return directLink(href);
    if (act === 'move' || act === 'copy') return relocate(act, [{ href, name, folder }]);
    if (act === 'delete') {
      if (!confirm('删除「' + name + '」？会移到网盘的回收站')) return;
      run('删除', () => call('DELETE', href));
      return;
    }
    const next = (prompt('新名称', name) || '').trim();
    if (!next || next === name) return;
    if (invalid(next)) return say('名称不能包含 / 或 \\', true);
    if (names.has(next)) return say('已存在同名文件或文件夹', true);
    const dest = location.origin + base + encodeURIComponent(next) + (folder === 'true' ? '/' : '');
    run('重命名', () => call('MOVE', href, { Destination: dest, Overwrite: 'F' }));
  });
  // 分享、直链不刷新页面，结果用弹窗给出，方便复制
  async function post(href, action, body) {
    const res = await fetch(href + '?action=' + action, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body || {}),
      credentials: 'same-origin',
    });
    const text = await res.text();
    let json = null;
    try { json = JSON.parse(text); } catch (e) {}
    if (!res.ok) throw new Error((json && json.message) || text || ('HTTP ' + res.status));
    return json.data;
  }
  function show(title, text) {
    if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(text).catch(() => {});
    prompt(title + (window.isSecureContext ? '（已复制）' : ''), text);
  }
  async function busyTask(label, task) {
    document.body.classList.add('busy');
    say(label + '…');
    try { await task(); } catch (e) { say(label + '失败：' + e.message, true); }
    finally { document.body.classList.remove('busy'); }
  }
  function share(hrefs, label) {
    const days = prompt('分享「' + label + '」：有效天数（留空为永久）', '');
    if (days === null) return;
    if (days.trim() && !/^[1-9][0-9]*$/.test(days.trim())) return say('有效天数须为正整数', true);
    const code = prompt('提取码（4 位字母或数字，留空不设）', '');
    if (code === null) return;
    if (code.trim() && !/^[A-Za-z0-9]{4}$/.test(code.trim())) return say('提取码须为 4 位字母或数字', true);
    const body = { expireDays: days.trim() ? Number(days.trim()) : null, password: code.trim() || null };
    busyTask('生成分享链接', async () => {
      const link = hrefs.length === 1
        ? await post(hrefs[0], 'share', body)
        : await shareMany(hrefs, body);
      say('分享链接已生成');
      if (link.warning) alert(link.warning);
      const text = link.url + (link.password ? '  提取码：' + link.password : '');
      show('分享链接' + (link.expiresAt ? '（' + link.expiresAt + ' 到期）' : '（永久有效）'), text);
    });
  }
  // 多选时走 REST 接口，一次分享到同一个链接
  async function shareMany(hrefs, body) {
    const paths = hrefs.map(h => decodeURIComponent(h.replace(/^\/dav/, '').replace(/\/$/, '')));
    const res = await fetch('/api/fs/share', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(Object.assign({ paths }, body)),
      credentials: 'same-origin',
    });
    const json = await res.json().catch(() => null);
    if (!res.ok) throw new Error((json && json.message) || ('HTTP ' + res.status));
    return json.data;
  }
  function directLink(href) {
    busyTask('获取直链', async () => {
      const d = await post(href, 'link');
      if (d.proxyOnly || !d.url) {
        say('这个网盘的直链要带账号 Cookie，不能直接给别人，请用“下载”', true);
        return;
      }
      say('已获取直链');
      show('临时直链（有时效，部分网盘还要特定请求头）', d.url);
    });
  }
  function relocate(act, items) {
    const label = act === 'move' ? '移动' : '复制';
    const here = decodeURIComponent(base.replace(/^\/dav/, ''));
    const target = (prompt(label + '到哪个文件夹？填集中盘路径，只能是同一个网盘里的文件夹', here) || '').trim();
    if (!target) return;
    const segs = target.split('/').filter(Boolean);
    if (!segs.length) return say('不能' + label + '到根目录', true);
    const dir = '/dav/' + segs.map(encodeURIComponent).join('/') + '/';
    run(label, async () => {
      for (const it of items) {
        const dest = location.origin + dir + encodeURIComponent(it.name) + (it.folder === 'true' ? '/' : '');
        await call(act === 'move' ? 'MOVE' : 'COPY', it.href, { Destination: dest, Overwrite: 'F' });
      }
    });
  }
  const all = document.getElementById('all');
  const picks = () => [...document.querySelectorAll('.pick')];
  const chosenItems = () => picks().filter(p => p.checked).map(p => p.dataset);
  if (all) all.onchange = () => picks().forEach(p => { p.checked = all.checked; });
  const shareSel = document.getElementById('share-sel');
  if (shareSel) shareSel.onclick = () => {
    const items = chosenItems();
    if (!items.length) return say('先勾选要分享的项目', true);
    share(items.map(i => i.href), items.length === 1 ? items[0].name : items.length + ' 项');
  };
  const moveSel = document.getElementById('move-sel');
  if (moveSel) moveSel.onclick = () => {
    const items = chosenItems();
    if (!items.length) return say('先勾选要移动的项目', true);
    relocate('move', items);
  };
  const remove = document.getElementById('remove');
  if (remove) remove.onclick = () => {
    const chosen = chosenItems().map(i => i.href);
    if (!chosen.length) return say('先勾选要删除的项目', true);
    if (!confirm('删除选中的 ' + chosen.length + ' 项？会移到网盘的回收站')) return;
    run('删除', async () => { for (const href of chosen) await call('DELETE', href); });
  };
})();
"#;

async fn put(hub: &Hub, path: &str, body: Body) -> HubResult<Response> {
    // WebDAV 的 PUT 本来就是覆盖；空文件跳过（见 Hub::upload）
    hub.upload(path, body, true, true).await?;
    Ok(status(StatusCode::CREATED))
}

async fn mkcol(hub: &Hub, path: &str) -> HubResult<Response> {
    match hub.mkdir(path, false).await {
        Ok(_) => Ok(status(StatusCode::CREATED)),
        // 规范要求已存在时回 405
        Err(e) if e.status == StatusCode::CONFLICT => Err(HubError::new(StatusCode::METHOD_NOT_ALLOWED, e.message)),
        // 父目录不存在时回 409
        Err(e) if e.status == StatusCode::NOT_FOUND => Err(HubError::conflict(e.message)),
        Err(e) => Err(e),
    }
}

async fn relocate(hub: &Hub, path: &str, headers: &HeaderMap, op: Op) -> HubResult<Response> {
    let destination = headers
        .get("Destination")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| HubError::bad("缺少 Destination"))?;
    // Destination 可能是完整地址，也可能只有路径
    let dst_path = match destination.find("://") {
        Some(i) => {
            let rest = &destination[i + 3..];
            rest.find('/').map_or("/", |j| &rest[j..])
        }
        None => destination,
    };
    let dst_path = dst_path.split(['?', '#']).next().unwrap_or(dst_path);
    if !dst_path.starts_with(PREFIX) {
        return Err(HubError::new(StatusCode::BAD_GATEWAY, "目标不在本服务的 WebDAV 里"));
    }
    let dst = decode_path(dst_path);
    let overwrite = headers
        .get("Overwrite")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| !v.trim().eq_ignore_ascii_case("F"));
    let existed = hub.relocate(path, &dst, op, overwrite).await?;
    Ok(status(if existed { StatusCode::NO_CONTENT } else { StatusCode::CREATED }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(decode_path("/dav"), "/");
        assert_eq!(decode_path("/dav/%E9%98%BF%E9%87%8C/a%20b.txt"), "/阿里/a b.txt");
        assert_eq!(href("/阿里/a b.txt", false), "/dav/%E9%98%BF%E9%87%8C/a%20b.txt");
        assert_eq!(href("/阿里", true), "/dav/%E9%98%BF%E9%87%8C/");
        assert_eq!(href("/", true), "/dav/");
        assert!(http_date("2026-11-27 16:30").is_some_and(|d| d.ends_with("GMT")));
    }
}
