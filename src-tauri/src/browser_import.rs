//! 从本机 Chrome / Edge 浏览器导入已登录网盘账号的 Cookie。
//!
//! 两条读取路径，全程普通用户权限（不需要管理员）：
//! 1. 直读：复制 Cookies 数据库临时副本 → 用 Local State 里 DPAPI 加密的密钥解出
//!    v10 / v11 条目；
//! 2. 浏览器代解：Chrome / Edge 127+ 的部分 Cookie 换成了应用级加密（v20），密钥要
//!    浏览器自己的提权服务（elevation service）才解得开。这里不再碰密钥——把配置
//!    复制到临时目录后，用浏览器本体以无头模式 + DevTools 调试端口拉起：提权服务
//!    校验的是调用方路径，真身启动天然通过，浏览器自己把 Cookie 解成明文，AllPan
//!    只通过协议读取；
//! 3. 浏览器在运行时会独占锁定 Cookies 数据库，两条路径都读不了：扫描结果里带上
//!    占用的浏览器名，界面提供「关闭浏览器并重试」（先温和关窗，超时再强杀进程）。
//!
//! 只处理网盘域名命中的条目，其他网站的 Cookie、浏览记录一概不碰；解密都在本机完成，
//! 结果交给前端由用户勾选后才写进系统凭据管理器，临时副本读完立即删除。

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine;
use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::State;
use uuid::Uuid;

use crate::accounts::{DriveAccount, DriveManager};
use crate::drive::DriveKind;
use crate::error::{AppError, Result};
use crate::secrets;

/// 支持导入的网盘及其 Cookie 主域。浏览器把登录 Cookie 存在主域上（BDUSS 在 .baidu.com、
/// 夸克的会话在 .quark.cn），所以按主域匹配，只匹配网盘子域会一条都找不到
const DOMAINS: &[(DriveKind, &str)] = &[
    (DriveKind::Baidu, "baidu.com"),
    (DriveKind::Pan115, "115.com"),
    (DriveKind::Quark, "quark.cn"),
    (DriveKind::Uc, "uc.cn"),
    (DriveKind::C139, "139.com"),
    // 天翼云盘主站已迁移到 dlife.cn，但会话 Cookie 还在 .189.cn 上
    (DriveKind::Tianyi, "189.cn"),
    (DriveKind::Tianyi, "dlife.cn"),
    // 经典蓝奏云的登录凭据（ylogin / phpdisk_info）种在 woozooo.com 主域上
    (DriveKind::LanzouClassic, "woozooo.com"),
];

const COPY_RETRIES: u32 = 5;
const COPY_RETRY_DELAY: Duration = Duration::from_millis(400);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCookieEntry {
    browser: String,
    profile: String,
    kind: DriveKind,
    /// "cookie" = 网站登录 Cookie；"token" = localStorage 里的刷新令牌
    source: String,
    /// 完整的 Cookie 请求头值（k=v; k2=v2），和手动粘贴的内容一样；令牌条目为空
    cookie: String,
    /// Cookie 名列表，给用户核对；令牌条目为空
    names: Vec<String>,
    /// 添加账号用的凭据：Cookie 条目是 {cookie: 请求头}，令牌条目是 {refreshToken, ...}
    credentials: BTreeMap<String, String>,
    /// 读完仍解不开而跳过的条数（正常情况下 v20 由浏览器代解，只剩损坏条目）
    undecryptable: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserImportScan {
    entries: Vec<BrowserCookieEntry>,
    /// 浏览器层面的问题（没装、复制失败、代解失败），给用户看
    notes: Vec<String>,
    /// 正在运行、锁着 Cookie 数据库的浏览器名，界面据此提供关闭重试按钮
    busy: Vec<String>,
}

#[tauri::command]
pub async fn browser_import_scan(manager: State<'_, DriveManager>) -> Result<BrowserImportScan> {
    let mut scan = tokio::task::spawn_blocking(direct_scan)
        .await
        .map_err(|e| AppError::Internal(format!("扫描任务被中断（{e}）")))??;
    // v20 条目交给浏览器本体代解（无需管理员）；代解吐出的是全量明文，
    // 顶掉直读结果避免同一账号出现两份
    for (name, user_data) in std::mem::take(&mut scan.v20_pending) {
        if scan.busy.iter().any(|b| b == &name) {
            continue;
        }
        match cdp_scan(&name, &user_data).await {
            Ok((entries, failures)) => {
                scan.entries.retain(|e| e.browser != name);
                scan.entries.extend(entries);
                scan.notes.extend(failures);
            }
            Err(e) => scan.notes.push(format!(
                "{name}：新版应用级加密的 Cookie 自动读取失败（{e}）；可以在添加页面手动粘贴 Cookie"
            )),
        }
    }
    // 和已添加的账号比对身份：重复的不出条目，给一条说明
    let identities = existing_identities(&manager.list());
    let mut skipped = Vec::new();
    scan.entries.retain(|entry| {
        let Some(identity) = entry_identity(entry) else { return true };
        let known = identities
            .get(entry.kind.as_str())
            .and_then(|list| list.iter().find(|(value, _)| *value == identity));
        if let Some((_, name)) = known {
            skipped.push(format!(
                "{}·{}：{} 的这个账号已经添加过了（「{name}」），不再重复导入",
                entry.browser, entry.profile, kind_label(&entry.kind)
            ));
            false
        } else {
            true
        }
    });
    scan.notes.extend(skipped);
    Ok(BrowserImportScan {
        entries: dedupe(scan.entries),
        notes: scan.notes,
        busy: scan.busy,
    })
}

/// 关闭指定浏览器（先温和关窗，超时再强杀进程），给「浏览器占用中」的重试按钮用。
/// 返回是否真的执行了关闭（浏览器本来就没在跑时返回 false）
#[tauri::command]
pub async fn browser_import_close_browser(browser: String) -> Result<bool> {
    tokio::task::spawn_blocking(move || close_browser_sync(&browser))
        .await
        .map_err(|e| AppError::Internal(format!("关闭任务被中断（{e}）")))?
}

// ---- 直读路径：复制数据库 + DPAPI 密钥解 v10 / v11 ----

/// 直读扫描结果；v20 条目本地解不开，记下浏览器交给代解路径
#[derive(Default)]
struct DirectScan {
    entries: Vec<BrowserCookieEntry>,
    notes: Vec<String>,
    busy: Vec<String>,
    v20_pending: Vec<(String, PathBuf)>,
}

#[cfg(windows)]
fn direct_scan() -> Result<DirectScan> {
    let root = std::env::var("LOCALAPPDATA").map_err(|_| AppError::Internal("找不到 %LOCALAPPDATA% 目录".into()))?;
    let root = Path::new(&root);
    // 两个浏览器的数据目录是固定的，全部用字面量逐段拼接，读取范围再用 contained 圈住
    let browsers = [
        ("Chrome", root.join("Google").join("Chrome").join("User Data")),
        ("Edge", root.join("Microsoft").join("Edge").join("User Data")),
    ];
    let mut scan = DirectScan::default();
    for (name, user_data) in &browsers {
        // 配置目录可能被人换成符号链接，读之前先确认没跑出本地应用数据
        if !contained(root, user_data) {
            scan.notes.push(format!("{name}：数据目录不在本地应用数据里，已跳过"));
            continue;
        }
        if !user_data.is_dir() {
            scan.notes.push(format!("{name}：没有找到数据目录，可能没有安装或从未用浏览器上网"));
            continue;
        }
        // 浏览器在运行时会独占锁定 Cookies 数据库，直读和代解都做不了，交给界面处理
        if process_running(image_name(name)) {
            scan.busy.push((*name).to_owned());
            continue;
        }
        let key = match aes_key(user_data) {
            Some(key) => Some(key),
            None => {
                scan.notes.push(format!(
                    "{name}：读不出 Cookie 的解密密钥，旧版加密的条目会跳过；新版加密的条目稍后会交给浏览器代解"
                ));
                None
            }
        };
        let mut v20 = 0u32;
        let mut undecryptable = 0u32;
        for profile in profile_dirs(user_data) {
            let profile_name = profile.file_name().unwrap_or_default().to_string_lossy().to_string();
            match read_profile_cookies(&profile, key.as_ref()) {
                Ok(found) => {
                    if !found.rows.is_empty() {
                        eprintln!(
                            "[allpan] 浏览器导入：{name}·{profile_name} 直读解出 {} 条网盘 Cookie（另有 {} 条新版加密）",
                            found.rows.len(),
                            found.v20
                        );
                        let (entries, notes) = group_by_kind(name, &profile_name, found.rows, 0);
                        scan.entries.extend(entries);
                        scan.notes.extend(notes);
                    }
                    v20 += found.v20;
                    undecryptable += found.undecryptable;
                }
                Err(e) => scan.notes.push(format!("{name}·{profile_name}：{e}")),
            }
            // 阿里云盘 / 迅雷的凭据不在 Cookie 里，从网页数据（localStorage）提取
            match read_local_storage(&profile) {
                Ok(origins) => {
                    let tokens = ls_entries(name, &profile_name, origins);
                    if !tokens.is_empty() {
                        eprintln!(
                            "[allpan] 浏览器导入：{name}·{profile_name} 从网页数据提取 {} 个令牌账号",
                            tokens.len()
                        );
                        scan.entries.extend(tokens);
                    }
                }
                Err(e) => scan.notes.push(format!("{name}·{profile_name}：网页令牌读取失败：{e}")),
            }
        }
        // 有新版加密条目 → 交给浏览器代解；成功后其全量结果顶掉直读条目
        if v20 > 0 {
            scan.v20_pending.push(((*name).to_owned(), user_data.clone()));
        }
        if undecryptable > 0 {
            if key.is_none() {
                scan.notes.push(format!(
                    "{name}：有 {undecryptable} 条旧版加密的 Cookie 解不开（读不出解密密钥），请手动粘贴"
                ));
            } else {
                eprintln!("[allpan] 浏览器导入：{name} 有 {undecryptable} 条旧版加密条目解不开");
            }
        }
    }
    Ok(scan)
}

#[cfg(not(windows))]
fn direct_scan() -> Result<DirectScan> {
    Err(AppError::Unsupported("从浏览器导入目前只支持 Windows"))
}

/// 读取范围钉在 base 目录里：目录可能被换成符号链接，读之前先确认没跑出去
#[cfg(windows)]
fn contained(base: &Path, path: &Path) -> bool {
    let Ok(base) = base.canonicalize() else { return false };
    let Ok(path) = path.canonicalize() else { return false };
    path.starts_with(&base)
}

struct CookieRow {
    kind: DriveKind,
    /// Cookie 存在哪个 host 上（SQLite 的 host_key / CDP 的 domain）
    host: String,
    name: String,
    value: String,
}

/// 各网盘实际调用的 API 域名：Cookie 请求头按它拼，和浏览器访问该域名时实际发送的一致。
/// 直接把所有子域的 Cookie 全拼上会带入冲突值（如 STOKEN 同时存在 pan/passport/kuku 三份），
/// 服务端就不认了
const API_HOSTS: &[(DriveKind, &str)] = &[
    (DriveKind::Baidu, "pan.baidu.com"),
    (DriveKind::Pan115, "115.com"),
    (DriveKind::Quark, "pan.quark.cn"),
    (DriveKind::Uc, "drive.uc.cn"),
    (DriveKind::C139, "yun.139.com"),
    (DriveKind::Tianyi, "api.cloud.189.cn"),
    (DriveKind::LanzouClassic, "pc.woozooo.com"),
];

/// 各网盘登录必需的 Cookie：缺了就拼不出能用的请求头，条目直接不出（比如只在浏览器里
/// 打开过 115 页面但没登录，会留下反爬标记之类的杂项 Cookie）
const REQUIRED_COOKIES: &[(DriveKind, &[&str])] = &[
    (DriveKind::Baidu, &["BDUSS"]),
    (DriveKind::Pan115, &["UID", "CID", "SEID"]),
    (DriveKind::Quark, &["__pus", "__puus"]),
    (DriveKind::Uc, &["__pus", "__puus"]),
    (DriveKind::C139, &["authorization"]),
    (DriveKind::Tianyi, &["COOKIE_LOGIN_USER"]),
    (DriveKind::LanzouClassic, &["ylogin", "phpdisk_info"]),
];

/// 各网盘用于识别「同一个账号」的稳定 Cookie（__puus / 刷新令牌这类会轮换的不能拿来比对）
const IDENTITY_COOKIES: &[(DriveKind, &[&str])] = &[
    (DriveKind::Baidu, &["BDUSS"]),
    (DriveKind::Pan115, &["UID"]),
    (DriveKind::Quark, &["b-user-id", "__pus"]),
    (DriveKind::Uc, &["b-user-id", "__pus"]),
    (DriveKind::C139, &["authorization"]),
    (DriveKind::Tianyi, &["COOKIE_LOGIN_USER"]),
    (DriveKind::LanzouClassic, &["ylogin"]),
];

fn api_host(kind: &DriveKind) -> Option<&'static str> {
    API_HOSTS.iter().find(|(k, _)| k == kind).map(|(_, host)| *host)
}

fn kind_label(kind: &DriveKind) -> &'static str {
    match kind {
        DriveKind::Alipan => "阿里云盘",
        DriveKind::Baidu => "百度网盘",
        DriveKind::Pan115 => "115 网盘",
        DriveKind::Quark => "夸克网盘",
        DriveKind::Uc => "UC 网盘",
        DriveKind::C139 => "移动云盘",
        DriveKind::LanzouClassic => "蓝奏云经典版",
        DriveKind::Xunlei => "迅雷",
        _ => "网盘",
    }
}

/// Cookie 是否能随对 target 的请求一起发送（带点的是域 Cookie，不带点的是 host 专属）
fn cookie_hits_host(cookie_host: &str, target: &str) -> bool {
    let host = cookie_host.trim_start_matches('.').to_ascii_lowercase();
    let target = target.to_ascii_lowercase();
    host == target || (cookie_host.starts_with('.') && target.ends_with(&format!(".{host}")))
}

/// 同名 Cookie 的取用优先级：host 专属（2）> 域泛化（1），与浏览器实际发送的一致
fn host_specificity(cookie_host: &str, target: &str) -> u8 {
    if cookie_host.trim_start_matches('.').eq_ignore_ascii_case(target) {
        2
    } else {
        1
    }
}

/// 同一个浏览器、同一个配置文件里的 Cookie 按网盘合并成一条。
/// 缺登录必需凭据的不出条目，给一条说明（比如 115 只留了未登录时的杂项 Cookie）
fn group_by_kind(
    browser: &str,
    profile: &str,
    rows: Vec<CookieRow>,
    undecryptable: u32,
) -> (Vec<BrowserCookieEntry>, Vec<String>) {
    // 保持网盘在 DOMAINS 里的顺序
    let mut grouped: Vec<(DriveKind, Vec<CookieRow>)> = Vec::new();
    for row in rows {
        match grouped.iter_mut().find(|(kind, _)| kind == &row.kind) {
            Some((_, list)) => list.push(row),
            None => grouped.push((row.kind, vec![row])),
        }
    }
    let order = |kind: &DriveKind| DOMAINS.iter().position(|(k, _)| k == kind).unwrap_or(usize::MAX);
    grouped.sort_by_key(|(kind, _)| order(kind));
    let mut entries = Vec::new();
    let mut notes = Vec::new();
    for (kind, rows) in grouped {
        let target = api_host(&kind);
        // 按浏览器规则拼请求头：只带该 API 域名能收到的；同名多值取最特异的一份
        let mut best: Vec<(String, String, u8)> = Vec::new();
        for row in &rows {
            let Some(target) = target else {
                if !best.iter().any(|(n, _, _)| *n == row.name) {
                    best.push((row.name.clone(), row.value.clone(), 0));
                }
                continue;
            };
            if !cookie_hits_host(&row.host, target) {
                continue;
            }
            let specificity = host_specificity(&row.host, target);
            match best.iter().position(|(n, _, _)| *n == row.name) {
                Some(at) if best[at].2 >= specificity => {}
                Some(at) => best[at] = (row.name.clone(), row.value.clone(), specificity),
                None => best.push((row.name.clone(), row.value.clone(), specificity)),
            }
        }
        // 缺必需凭据的拼出来也登不上，跳过并说明
        let required = REQUIRED_COOKIES.iter().find(|(k, _)| k == &kind).map(|(_, names)| *names);
        let missing: Vec<&str> = required
            .unwrap_or(&[])
            .iter()
            .filter(|name| !best.iter().any(|(n, _, _)| n == *name))
            .copied()
            .collect();
        if !missing.is_empty() {
            if !rows.is_empty() {
                let missing_list = missing.join("、");
                notes.push(format!(
                    "{browser}·{profile}：发现 {} 条{label}的 Cookie，但缺少登录必需的 {missing_list}，可能没有在浏览器登录{label}，已跳过",
                    rows.len(),
                    label = kind_label(&kind),
                ));
            }
            continue;
        }
        if best.is_empty() {
            continue;
        }
        let cookie = best.iter().map(|(n, v, _)| format!("{n}={v}")).collect::<Vec<_>>().join("; ");
        let names = best.iter().map(|(n, _, _)| n.clone()).collect();
        let mut credentials = BTreeMap::new();
        credentials.insert("cookie".to_owned(), cookie.clone());
        entries.push(BrowserCookieEntry {
            browser: browser.to_owned(),
            profile: profile.to_owned(),
            kind,
            source: "cookie".into(),
            cookie,
            names,
            credentials,
            undecryptable,
        });
    }
    (entries, notes)
}

/// 不同浏览器、配置文件里可能存着同一个账号：凭据内容一样就只留一条
fn dedupe(entries: Vec<BrowserCookieEntry>) -> Vec<BrowserCookieEntry> {
    let fingerprint = |e: &BrowserCookieEntry| {
        let creds: Vec<String> = e.credentials.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{}|{}|{}", e.kind.as_str(), e.cookie, creds.join(";"))
    };
    let mut seen = std::collections::HashSet::new();
    entries.into_iter().filter(|e| seen.insert(fingerprint(e))).collect()
}

/// 从一组键值里按优先级取该网盘的身份 Cookie 值；会轮换的 Cookie（__puus 等）不参与比对
fn cookie_identity(kind: &DriveKind, pairs: &[(String, String)]) -> Option<String> {
    let names = IDENTITY_COOKIES.iter().find(|(k, _)| k == kind)?.1;
    names.iter().find_map(|name| {
        pairs.iter().find(|(n, v)| n == name && !v.is_empty()).map(|(_, v)| v.clone())
    })
}

/// 候选条目的身份：令牌条目用 userId（浏览器里的用户 ID，不随令牌轮换变化），退回刷新令牌
fn entry_identity(entry: &BrowserCookieEntry) -> Option<String> {
    match entry.source.as_str() {
        "token" => entry
            .credentials
            .get("userId")
            .filter(|v| !v.is_empty())
            .or_else(|| entry.credentials.get("refreshToken").filter(|v| !v.is_empty()))
            .cloned(),
        _ => {
            let pairs: Vec<(String, String)> = entry
                .cookie
                .split(';')
                .filter_map(|pair| {
                    let pair = pair.trim();
                    pair.split_once('=').map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
                })
                .collect();
            cookie_identity(&entry.kind, &pairs)
        }
    }
}

/// 已添加账号的身份表：网盘 → [(身份值, 账号名)]
fn existing_identities(accounts: &[DriveAccount]) -> BTreeMap<&'static str, Vec<(String, String)>> {
    let mut map: BTreeMap<&'static str, Vec<(String, String)>> = BTreeMap::new();
    for account in accounts {
        let Ok(credentials) = secrets::load(&account.id) else { continue };
        let identity = match credentials.get("cookie") {
            Some(cookie) => {
                let pairs: Vec<(String, String)> = cookie
                    .split(';')
                    .filter_map(|pair| {
                        let pair = pair.trim();
                        pair.split_once('=').map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
                    })
                    .collect();
                cookie_identity(&account.kind, &pairs)
            }
            None => credentials
                .get("userId")
                .filter(|v| !v.is_empty())
                .or_else(|| credentials.get("refreshToken").filter(|v| !v.is_empty()))
                .cloned(),
        };
        if let Some(identity) = identity {
            map.entry(account.kind.as_str()).or_default().push((identity, account.name.clone()));
        }
    }
    map
}

/// 带 Cookies 数据库的目录就是一个配置文件；符号链接的目录读不到范围内会被过滤掉
#[cfg(windows)]
fn profile_dirs(user_data: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(user_data)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| cookie_file(p).is_some_and(|f| contained(user_data, &f)))
        .collect();
    dirs.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    dirs
}

fn cookie_file(profile: &Path) -> Option<PathBuf> {
    let network = profile.join("Network").join("Cookies");
    if network.is_file() {
        return Some(network);
    }
    let legacy = profile.join("Cookies");
    legacy.is_file().then_some(legacy)
}

/// 复制一份再读：浏览器运行时会占用原数据库；偶尔复制失败就退避重试
fn read_profile_cookies(profile: &Path, key: Option<&Vec<u8>>) -> Result<ProfileCookies> {
    let source = cookie_file(profile).ok_or_else(|| AppError::Internal("没有找到 Cookies 数据库".into()))?;
    // 文件名是纯十六进制的 UUID，不含任何路径分隔符
    let tmp = std::env::temp_dir().join(format!("allpan-cookies-{}", Uuid::new_v4().simple()));
    let mut copied = false;
    let mut last = None;
    for _ in 0..COPY_RETRIES {
        match std::fs::copy(&source, &tmp) {
            Ok(_) => {
                copied = true;
                break;
            }
            Err(e) => last = Some(e),
        }
        std::thread::sleep(COPY_RETRY_DELAY);
    }
    if !copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(AppError::Internal(format!(
            "Cookies 数据库被占用，无法复制（{}）",
            last.map(|e| e.to_string()).unwrap_or_else(|| "未知原因".into())
        )));
    }
    let result = query_cookies(&tmp, key);
    let _ = std::fs::remove_file(&tmp);
    result
}

/// 单个配置文件的扫描结果
struct ProfileCookies {
    rows: Vec<CookieRow>,
    /// 新版应用级加密（v20）条数：本地解不开，交给浏览器代解路径
    v20: u32,
    /// 其他解不开的条数（多半是解密密钥读不出）
    undecryptable: u32,
}

fn query_cookies(db: &Path, key: Option<&Vec<u8>>) -> Result<ProfileCookies> {
    use rusqlite::OpenFlags;
    let open = |e: rusqlite::Error| AppError::Internal(format!("读取 Cookies 数据库失败：{e}"));
    let conn = rusqlite::Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(open)?;
    let mut stmt =
        conn.prepare("SELECT host_key, name, encrypted_value, value, expires_utc FROM cookies").map_err(open)?;
    let mut rows = Vec::new();
    let mut undecryptable = 0u32;
    let mut v20 = 0u32;
    let mut iter = stmt.query([]).map_err(open)?;
    while let Some(row) = iter.next().map_err(open)? {
        let host: String = row.get(0).map_err(open)?;
        let name: String = row.get(1).map_err(open)?;
        let encrypted: Option<Vec<u8>> = row.get(2).map_err(open)?;
        let plain: Option<String> = row.get(3).map_err(open)?;
        let expires_utc: Option<i64> = row.get(4).map_err(open)?;
        if expired(expires_utc) {
            continue;
        }
        let Some((kind, _)) = kind_for_host(&host) else { continue };
        let value = if let Some(v) = plain.filter(|v| !v.is_empty()) {
            v
        } else if let Some(v) = decrypt_value(encrypted.as_deref(), &host, key) {
            v
        } else {
            // v20 前缀的应用级加密条目单独计数，由浏览器代解路径处理
            if encrypted.as_deref().is_some_and(|e| e.starts_with(b"v20")) {
                v20 += 1;
            } else {
                undecryptable += 1;
            }
            continue;
        };
        rows.push(CookieRow { kind, host, name, value });
    }
    Ok(ProfileCookies { rows, v20, undecryptable })
}

fn kind_for_host(host: &str) -> Option<(DriveKind, &'static str)> {
    let host = host.trim_start_matches('.').to_ascii_lowercase();
    DOMAINS
        .iter()
        .find(|(_, suffix)| {
            let suffix = suffix.to_ascii_lowercase();
            host == suffix || host.ends_with(&format!(".{suffix}"))
        })
        .copied()
}

/// 过期的 Cookie 登录不了，直接跳过；0 表示会话 Cookie，保留
fn expired(expires_utc: Option<i64>) -> bool {
    let Some(expires_utc) = expires_utc.filter(|v| *v > 0) else { return false };
    let unix = expires_utc / 1_000_000 - 11_644_473_600;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    unix < now as i64
}

/// v10 / v11 前缀 + 12 字节 nonce + 密文（尾部 16 字节是校验标签）。
/// Chromium 从数据库 Schema 24 起，AES 明文 = SHA256(host_key)（带前导点）+ Cookie 值，
/// 开头的域指纹防跨站拷贝；老数据没有指纹，整段就是值
fn decrypt_value(encrypted: Option<&[u8]>, host: &str, key: Option<&Vec<u8>>) -> Option<String> {
    let encrypted = encrypted?;
    if !encrypted.starts_with(b"v10") && !encrypted.starts_with(b"v11") {
        return None;
    }
    let key = key?;
    if encrypted.len() < 3 + 12 + 16 {
        return None;
    }
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let nonce = Nonce::from_slice(&encrypted[3..15]);
    let plain = cipher.decrypt(nonce, &encrypted[15..]).ok()?;
    let expected = Sha256::digest(host.as_bytes());
    let value = if plain.len() >= 32 && &plain[..32] == expected.as_slice() {
        &plain[32..]
    } else {
        &plain[..]
    };
    String::from_utf8(value.to_vec()).ok()
}

// ---- 浏览器代解路径（v20 应用级加密）----
// 密钥由浏览器的提权服务加密保管，本地绕开需要管理员。换个思路：把配置复制到临时目录，
// 用浏览器本体以无头模式 + 调试端口拉起——提权服务校验的是调用方路径，真身启动天然通过，
// 浏览器自己把 Cookie 解成明文，AllPan 只通过 DevTools 协议读取。

/// DevTools 协议吐回的 Cookie（expires 单位是 Unix 秒，0 表示会话 Cookie）
#[derive(Deserialize)]
struct CdpCookie {
    name: String,
    #[serde(default)]
    value: String,
    domain: String,
    #[serde(default)]
    expires: f64,
}

/// 临时配置目录守卫：无论成功失败，最后都把副本删干净
#[cfg(windows)]
struct StagedData(PathBuf);

#[cfg(windows)]
impl Drop for StagedData {
    fn drop(&mut self) {
        // 进程刚被杀时句柄可能还没释放，重试几次
        for _ in 0..3 {
            match std::fs::remove_dir_all(&self.0) {
                Ok(_) => return,
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }
}

/// 出错提前返回时也要把无头浏览器进程收掉。
/// 句柄由本模块独占持有、只在本线程使用，跨 .await 挂起需要显式声明 Send
#[cfg(windows)]
struct LaunchedBrowser(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for LaunchedBrowser {}
#[cfg(windows)]
unsafe impl Sync for LaunchedBrowser {}

#[cfg(windows)]
impl Drop for LaunchedBrowser {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::TerminateProcess;
        // 结束主进程；网络服务、GPU 等子进程监测到父进程退出后会自行结束
        unsafe {
            TerminateProcess(self.0, 1);
            CloseHandle(self.0);
        }
    }
}

/// 浏览器代解路径：把配置复制到临时目录，无头启动浏览器逐个配置文件读 Cookie。
/// 返回按网盘分好组的条目和逐个配置文件的失败说明
#[cfg(windows)]
async fn cdp_scan(browser: &str, user_data: &Path) -> Result<(Vec<BrowserCookieEntry>, Vec<String>)> {
    let exe = browser_exe(browser)?;
    let (staged, profiles) = stage_profiles(user_data)?;
    eprintln!(
        "[allpan] 浏览器导入：{browser} 有 {} 个配置文件的 Cookie 交给浏览器代解（v20）",
        profiles.len()
    );
    let mut entries = Vec::new();
    let mut failures = Vec::new();
    for profile in &profiles {
        match launch_and_read(&exe, &staged.0, profile).await {
            Ok(rows) => {
                eprintln!("[allpan] 浏览器导入：{browser}·{profile} 浏览器代解读出 {} 条网盘 Cookie", rows.len());
                let (grouped, notes) = group_by_kind(browser, profile, rows, 0);
                entries.extend(grouped);
                failures.extend(notes);
            }
            Err(e) => {
                eprintln!("[allpan] 浏览器导入：{browser}·{profile} 浏览器代解失败：{e}");
                failures.push(format!("{browser}·{profile}：{e}"));
            }
        }
    }
    if entries.is_empty() && !failures.is_empty() {
        return Err(AppError::Internal(failures.join("；")));
    }
    Ok((entries, failures))
}

/// 把 Local State 和各配置文件的 Cookies 数据库复制进临时目录（结构保持原样：
/// 新版在 Network/ 下，旧版直接在配置文件根下），浏览器按复制本启动，原目录只读不动
#[cfg(windows)]
fn stage_profiles(user_data: &Path) -> Result<(StagedData, Vec<String>)> {
    let staged = StagedData(std::env::temp_dir().join(format!("allpan-cdp-{}", Uuid::new_v4().simple())));
    std::fs::create_dir_all(&staged.0).map_err(|e| AppError::Internal(format!("创建临时目录失败（{e}）")))?;
    // 解密密钥都在 Local State 里，必须带上
    std::fs::copy(user_data.join("Local State"), staged.0.join("Local State"))
        .map_err(|e| AppError::Internal(format!("复制 Local State 失败（{e}）")))?;
    let mut profiles = Vec::new();
    for profile in profile_dirs(user_data) {
        let Some(name) = profile.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        let Some(source) = cookie_file(&profile) else { continue };
        let rel = source.strip_prefix(&profile).unwrap_or_else(|_| Path::new("Network/Cookies"));
        let dest = staged.0.join(&name).join(rel);
        let Some(dest_dir) = dest.parent() else { continue };
        std::fs::create_dir_all(dest_dir).map_err(|e| AppError::Internal(format!("创建临时配置目录失败（{e}）")))?;
        // journal / wal 等副档一起带走，避免副本缺事务日志打不开
        let prefix = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut copied_db = false;
        if let Some(dir) = source.parent()
            && let Ok(listing) = std::fs::read_dir(dir)
        {
            for entry in listing.flatten() {
                let fname = entry.file_name().to_string_lossy().into_owned();
                if fname.starts_with(&prefix) {
                    let target = dest_dir.join(&fname);
                    if std::fs::copy(entry.path(), target).is_ok() && fname == prefix {
                        copied_db = true;
                    }
                }
            }
        }
        if copied_db {
            profiles.push(name);
        }
    }
    if profiles.is_empty() {
        return Err(AppError::Internal("没有复制到任何 Cookies 数据库".into()));
    }
    Ok((staged, profiles))
}

/// 无头启动浏览器并读取该配置文件的全部 Cookie（浏览器自己解密，AllPan 只收明文）
#[cfg(windows)]
async fn launch_and_read(exe: &Path, data_dir: &Path, profile: &str) -> Result<Vec<CookieRow>> {
    let port = free_port()?;
    let handle = spawn_browser(exe, data_dir, profile, port)?;
    // 出错提前返回时也要把无头浏览器进程收掉
    let launched = LaunchedBrowser(handle);
    wait_debug_ready(&launched, port).await?;
    let cookies = read_cookies_over_cdp(port).await?;
    Ok(cdp_cookie_rows(&cookies))
}

/// 以无头模式启动浏览器本体。命令行由本地固定目录和固定开关拼成，不含任何外部输入
#[cfg(windows)]
fn spawn_browser(exe: &Path, data_dir: &Path, profile: &str, port: u16) -> Result<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};

    // NTFS 文件名本不允许引号，这里过滤是纵深防御：profile 名无论如何不能
    // 变成命令行注入的载体
    let profile = profile.replace('"', "");
    let args = format!(
        "\"{exe}\" --user-data-dir=\"{data}\" --profile-directory=\"{profile}\" --headless \
         --remote-debugging-port={port} --no-first-run --no-default-browser-check --disable-sync \
         --disable-background-networking --disable-component-update --disable-breakpad \
         --hide-crash-restore-bubble about:blank",
        exe = exe.display(),
        data = data_dir.display(),
        profile = profile,
        port = port,
    );
    let mut exe_wide: Vec<u16> = exe.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let mut cmd_wide: Vec<u16> = args.encode_utf16().chain(std::iter::once(0)).collect();
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            exe_wide.as_mut_ptr(),
            cmd_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(AppError::Internal(format!("无法以无头模式启动浏览器（错误码 {err}）")));
    }
    // 线程句柄用完即关；进程句柄交给 LaunchedBrowser 统一收尾
    unsafe { CloseHandle(pi.hThread) };
    Ok(pi.hProcess)
}

/// 挑一个当前空闲的本地端口给浏览器的调试端点用
#[cfg(windows)]
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| AppError::Internal(format!("找不到可用的本地端口（{e}）")))?;
    let port = listener
        .local_addr()
        .map_err(|e| AppError::Internal(format!("读取本地端口失败（{e}）")))?
        .port();
    drop(listener);
    Ok(port)
}

/// 轮询调试端口直到就绪；进程提前退出说明启动参数或配置副本有问题
#[cfg(windows)]
async fn wait_debug_ready(launched: &LaunchedBrowser, port: u16) -> Result<()> {
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_millis(900))
        .build()
        .map_err(|e| AppError::Internal(format!("HTTP 客户端初始化失败（{e}）")))?;
    let url = format!("http://127.0.0.1:{port}/json/version");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        // WAIT_OBJECT_0（0）表示进程已退出
        if unsafe { WaitForSingleObject(launched.0, 0) } == 0 {
            return Err(AppError::Internal("浏览器进程提前退出，可能不支持无头模式或配置副本无法打开".into()));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::Internal("浏览器的调试端口迟迟没有就绪".into()));
        }
        // 固定指向我们自己拉起的浏览器调试端点（127.0.0.1），不是用户输入的地址
        if let Ok(resp) = http.get(&url).send().await
            && resp.status().is_success() {
                return Ok(());
            }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[cfg(windows)]
type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
#[cfg(windows)]
type WsSink = futures_util::stream::SplitSink<WsStream, tokio_tungstenite::tungstenite::Message>;
#[cfg(windows)]
type WsRead = futures_util::stream::SplitStream<WsStream>;

/// 连上调试端口，读完该配置文件的全部 Cookie
#[cfg(windows)]
async fn read_cookies_over_cdp(port: u16) -> Result<Vec<CdpCookie>> {
    use futures_util::StreamExt;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| AppError::Internal(format!("HTTP 客户端初始化失败（{e}）")))?;
    let targets: Value = http
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("读取调试目标列表失败（{e}）")))?
        .json()
        .await
        .map_err(|e| AppError::Internal(format!("调试目标列表不是有效 JSON（{e}）")))?;
    // Cookie 会话挂在页面目标上
    let ws_url = targets
        .as_array()
        .and_then(|list| {
            list.iter()
                .find(|t| {
                    t.get("type").and_then(Value::as_str) == Some("page")
                        && t.get("webSocketDebuggerUrl").and_then(Value::as_str).is_some()
                })
                .and_then(|t| t.get("webSocketDebuggerUrl").and_then(Value::as_str).map(str::to_owned))
        })
        .ok_or_else(|| AppError::Internal("调试端口上没有可用的页面目标".into()))?;
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| AppError::Internal(format!("连接浏览器调试端口失败（{e}）")))?;
    let (mut sink, mut read) = ws.split();
    // Storage.getCookies 是现行接口；老版本没有时退回已弃用但可用的 Network.getAllCookies
    match cdp_request(&mut sink, &mut read, 1, "Storage.getCookies").await {
        Ok(result) => Ok(parse_cdp_cookies(result)),
        Err(_) => {
            let result = cdp_request(&mut sink, &mut read, 2, "Network.getAllCookies").await?;
            Ok(parse_cdp_cookies(result))
        }
    }
}

/// 发一条 DevTools 指令并等回对应的响应；期间的事件、心跳照常处理
#[cfg(windows)]
async fn cdp_request(sink: &mut WsSink, read: &mut WsRead, id: u64, method: &str) -> Result<Value> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    sink.send(Message::text(json!({ "id": id, "method": method }).to_string()))
        .await
        .map_err(|e| AppError::Internal(format!("发送调试指令失败（{e}）")))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let msg = tokio::time::timeout_at(deadline, read.next())
            .await
            .map_err(|_| AppError::Internal("等待浏览器调试响应超时".into()))?
            .ok_or_else(|| AppError::Internal("浏览器的调试连接已断开".into()))?
            .map_err(|e| AppError::Internal(format!("读取调试响应失败（{e}）")))?;
        match msg {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(text.as_str())
                    .map_err(|e| AppError::Internal(format!("调试响应不是有效 JSON（{e}）")))?;
                if value.get("id").and_then(Value::as_u64) != Some(id) {
                    continue; // 事件或别的响应，跳过
                }
                if let Some(error) = value.get("error") {
                    return Err(AppError::Internal(format!("{method} 被拒绝（{error}）")));
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            // 心跳要回，不然浏览器会掐掉连接
            Message::Ping(payload) => {
                let _ = sink.send(Message::Pong(payload)).await;
            }
            Message::Close(frame) => {
                return Err(AppError::Internal(format!("浏览器主动关闭了调试连接（{frame:?}）")));
            }
            _ => {}
        }
    }
}

fn parse_cdp_cookies(result: Value) -> Vec<CdpCookie> {
    result
        .get("cookies")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|c| serde_json::from_value(c.clone()).ok()).collect())
        .unwrap_or_default()
}

/// 只留网盘域名命中、有值且没过期的条目
fn cdp_cookie_rows(cookies: &[CdpCookie]) -> Vec<CookieRow> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as f64;
    cookies
        .iter()
        .filter(|c| !c.value.is_empty())
        // expires <= 0 是会话 Cookie，保留
        .filter(|c| c.expires <= 0.0 || c.expires > now)
        .filter_map(|c| {
            kind_for_host(&c.domain).map(|(kind, _)| CookieRow {
                kind,
                host: c.domain.clone(),
                name: c.name.clone(),
                value: c.value.clone(),
            })
        })
        .collect()
}

// ---- 网页数据（localStorage）提取：阿里云盘 / 迅雷的刷新令牌 ----
// 这两家网页版不把凭据放进 Cookie，而是存进 localStorage（LevelDB）。整个目录复制到
// 临时位置再打开（LevelDB 打开会写 LOCK、恢复日志，绝不动原目录），按 origin + 键名提取。

/// 一个 origin 下收集到的网页数据文本
#[cfg(windows)]
struct LsOrigin {
    origin: String,
    values: BTreeMap<String, String>,
}

/// 读一个浏览器配置文件的 localStorage；没有这个目录（旧版浏览器）返回空
#[cfg(windows)]
fn read_local_storage(profile: &Path) -> Result<Vec<LsOrigin>> {
    use rusty_leveldb::LdbIterator;

    let source = profile.join("Local Storage").join("leveldb");
    if !source.is_dir() {
        return Ok(Vec::new());
    }
    let staged = StagedData(std::env::temp_dir().join(format!("allpan-ls-{}", Uuid::new_v4().simple())));
    copy_dir(&source, &staged.0)?;
    let mut db = rusty_leveldb::DB::open(&staged.0, rusty_leveldb::Options::default())
        .map_err(|st| AppError::Internal(format!("打开网页数据库失败（{st:?}）")))?;
    let mut iter = db
        .new_iter()
        .map_err(|st| AppError::Internal(format!("遍历网页数据库失败（{st:?}）")))?;
    let mut origins: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    while let Some((key, value)) = iter.next() {
        let Some((origin, name)) = decode_ls_key(&key) else { continue };
        let Some(text) = decode_ls_value(&value) else { continue };
        // 令牌都是短字符串；超大的只有埋点数据，不收
        if text.len() > 1024 * 1024 {
            continue;
        }
        origins.entry(origin).or_default().insert(name, text);
    }
    Ok(origins.into_iter().map(|(origin, values)| LsOrigin { origin, values }).collect())
}

/// 整目录复制：leveldb 的 CURRENT / MANIFEST / .log / .ldb 缺一不可
#[cfg(windows)]
fn copy_dir(source: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest).map_err(|e| AppError::Internal(format!("创建临时目录失败（{e}）")))?;
    let entries =
        std::fs::read_dir(source).map_err(|e| AppError::Internal(format!("读取网页数据库目录失败（{e}）")))?;
    for entry in entries.flatten() {
        let target = dest.join(entry.file_name());
        let is_dir = entry
            .file_type()
            .map_err(|e| AppError::Internal(format!("读取文件属性失败（{e}）")))?
            .is_dir();
        if is_dir {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)
                .map_err(|e| AppError::Internal(format!("复制网页数据库文件失败（{e}）")))?;
        }
    }
    Ok(())
}

/// key 布局：`_` + origin + 0x00 + (0x01 + UTF-8 键名 | 0x00 + UTF-16LE 键名)
#[cfg(windows)]
fn decode_ls_key(key: &[u8]) -> Option<(String, String)> {
    if key.first() != Some(&b'_') {
        return None;
    }
    let sep = key.iter().position(|b| *b == 0)?;
    let origin = String::from_utf8_lossy(&key[1..sep]).into_owned();
    if !origin.starts_with("http") {
        return None;
    }
    let name = match key.get(sep + 1)? {
        0x01 => String::from_utf8_lossy(&key[sep + 2..]).into_owned(),
        0x00 => utf16le(&key[sep + 2..]),
        _ => return None,
    };
    Some((origin, name))
}

/// value 布局（Edge / Chrome 实测）：0x01 + UTF-8/latin1 文本 | 0x00 + UTF-16LE 文本
#[cfg(windows)]
fn decode_ls_value(value: &[u8]) -> Option<String> {
    match value.first()? {
        0x01 => Some(String::from_utf8_lossy(&value[1..]).into_owned()),
        0x00 => Some(utf16le(&value[1..])),
        _ => None,
    }
}

fn utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// 从一个 origin 的网页数据里认出网盘凭据（键名对照本机实测，见 ls 单元测试）
fn ls_credentials(origin: &str, values: &BTreeMap<String, String>) -> Option<(DriveKind, BTreeMap<String, String>)> {
    // 阿里云盘：网页版把登录态整体存进 `token` 键（JSON：refresh_token / device_id / access_token …）
    if origin.contains("alipan.com") || origin.contains("aliyundrive.com") {
        let json: Value = serde_json::from_str(values.get("token")?).ok()?;
        let refresh = json.get("refresh_token")?.as_str()?.trim();
        if refresh.is_empty() {
            return None;
        }
        let mut credentials = BTreeMap::new();
        credentials.insert("refreshToken".to_owned(), refresh.to_owned());
        // access token 还没过期的话先种子使用，导入瞬间不消耗轮换制的刷新令牌
        if let Some(access) = json.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("accessToken".to_owned(), access.to_owned());
        }
        if let Some(drive) = json.get("default_drive_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("defaultDriveId".to_owned(), drive.to_owned());
        }
        if let Some(device) = json.get("device_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("deviceId".to_owned(), device.to_owned());
        }
        // userId 用于驱动种子恢复，也用于和已添加账号比对身份
        if let Some(user) = json.get("user_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("userId".to_owned(), user.to_owned());
        }
        return Some((DriveKind::Alipan, credentials));
    }
    // 迅雷：网页版把令牌存成 credentials_<clientId>（JSON：refresh_token / access_token …），
    // 设备标识在同 origin 的 deviceid 键里
    if origin.contains("xunlei.com") {
        let json = values
            .iter()
            .find(|(name, _)| name.starts_with("credentials_"))
            .and_then(|(_, text)| serde_json::from_str::<Value>(text).ok())?;
        let refresh = json.get("refresh_token")?.as_str()?.trim();
        if refresh.is_empty() {
            return None;
        }
        let mut credentials = BTreeMap::new();
        credentials.insert("refreshToken".to_owned(), refresh.to_owned());
        // access token 还没过期的话先种子使用，导入瞬间不消耗轮换制的刷新令牌
        if let Some(access) = json.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("accessToken".to_owned(), access.to_owned());
        }
        // 种子是否可用由驱动按这个过期时间判断；过期了就在导入时刷新一次，失败早暴露
        if let Some(expires) = json.get("expires_at").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("expiresAt".to_owned(), expires.to_owned());
        }
        // 令牌是网页通道签发的，刷新也必须用网页通道的 client（无 secret）
        credentials.insert("clientId".to_owned(), crate::drive::xunlei::WEB_CLIENT_ID.to_owned());
        if let Some(device) = values.get("deviceid").map(String::as_str).filter(|s| !s.is_empty()) {
            credentials.insert("deviceId".to_owned(), device.to_owned());
        }
        // userId 用于驱动种子恢复，也用于和已添加账号比对身份
        let user = json
            .get("sub")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| json.get("user_id").and_then(Value::as_str).filter(|s| !s.is_empty()));
        if let Some(user) = user {
            credentials.insert("userId".to_owned(), user.to_owned());
        }
        // 浏览器 deviceid 是 devicesign 字符串（wdi10.<32hex 设备id><32hex 校验>），
        // captcha 签名链和 API 头用的是裸设备 id，传整串会被拒（invalid captcha_sign）
        let device = values.get("deviceid").map(String::as_str).filter(|s| !s.is_empty());
        let device_id = match device {
            Some(d) if d.len() == 70 && d.starts_with("wdi10.") => &d[6..38],
            Some(d) => d,
            None => return None,
        };
        credentials.insert("deviceId".to_owned(), device_id.to_owned());
        return Some((DriveKind::Xunlei, credentials));
    }
    None
}

/// 一个浏览器配置文件的网页数据 → 按网盘分组的令牌条目；同网盘多个 origin 只取优先级最高的
#[cfg(windows)]
fn ls_entries(browser: &str, profile: &str, origins: Vec<LsOrigin>) -> Vec<BrowserCookieEntry> {
    // pan.xunlei.com 的令牌属于网盘频道（i.xunlei.com 是通行证），www.alipan.com 优先于 auth / 老域名
    let tier = |origin: &str| -> u8 {
        if origin.contains("pan.xunlei") || origin.contains("www.alipan") {
            0
        } else if origin.contains("aliyundrive") || origin.contains("auth.alipan") {
            2
        } else {
            1
        }
    };
    let mut origins = origins;
    origins.sort_by_key(|o| tier(&o.origin));
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for origin in origins {
        if let Some((kind, credentials)) = ls_credentials(&origin.origin, &origin.values)
            && seen.insert(kind.as_str())
        {
            entries.push(BrowserCookieEntry {
                browser: browser.to_owned(),
                profile: profile.to_owned(),
                kind,
                source: "token".into(),
                cookie: String::new(),
                names: Vec::new(),
                credentials,
                undecryptable: 0,
            });
        }
    }
    entries
}

// ---- 浏览器进程定位与关闭 ----

#[cfg(windows)]
fn image_name(browser: &str) -> &'static str {
    match browser {
        "Chrome" => "chrome.exe",
        _ => "msedge.exe",
    }
}

/// 浏览器本体的常见安装位置（系统级 + 每用户级），代解路径要用真身启动
#[cfg(windows)]
fn browser_exe(browser: &str) -> Result<PathBuf> {
    const CHROME: &str = r"Google\Chrome\Application\chrome.exe";
    const EDGE: &str = r"Microsoft\Edge\Application\msedge.exe";
    let (relative, vars) = match browser {
        "Chrome" => (CHROME, ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]),
        _ => (EDGE, ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]),
    };
    for var in vars {
        if let Ok(base) = std::env::var(var) {
            let candidate = Path::new(&base).join(relative);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(AppError::Internal(format!(
        "没有找到 {browser} 的安装位置：数据目录在，但程序不在常见路径里；请确认浏览器安装完整"
    )))
}

/// 是否有该映像名的进程在跑（Chrome 后台模式、Edge 后台扩展都算占用）
#[cfg(windows)]
fn process_running(image: &str) -> bool {
    !process_pids(image).is_empty()
}

/// 列出该映像名的全部进程 PID
#[cfg(windows)]
fn process_pids(image: &str) -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut pids = Vec::new();
    unsafe {
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if String::from_utf16_lossy(&entry.szExeFile)
                    .trim_end_matches('\0')
                    .eq_ignore_ascii_case(image)
                {
                    pids.push(entry.th32ProcessID);
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
    }
    unsafe { CloseHandle(snapshot) };
    pids
}

/// 给该映像名进程的顶层窗口发关闭消息（温和退出，未保存内容不丢）
#[cfg(windows)]
fn post_close_to_windows(pids: &[u32]) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> i32 {
        // lparam 是调用方传入的 PID 列表指针，EnumWindows 期间一直有效
        unsafe {
            let pids = &*(lparam as *const Vec<u32>);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 && pids.contains(&pid) {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }
    let targets = pids.to_vec();
    unsafe { EnumWindows(Some(callback), (&targets as *const Vec<u32>).cast::<core::ffi::c_void>() as LPARAM) };
}

/// 结束单个进程
#[cfg(windows)]
fn terminate_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if !handle.is_null() {
        unsafe {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(windows)]
fn close_browser_sync(browser: &str) -> Result<bool> {
    let image = image_name(browser);
    if !process_running(image) {
        return Ok(false);
    }
    // 温和退出：给所有顶层窗口发关闭消息，用户没保存的内容不会丢
    post_close_to_windows(&process_pids(image));
    for _ in 0..10 {
        if !process_running(image) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // 还在（最小化到托盘、后台模式）就强杀全部同名进程；界面已提示未保存内容会丢
    for pid in process_pids(image) {
        terminate_process(pid);
    }
    for _ in 0..10 {
        if !process_running(image) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(true)
}

#[cfg(not(windows))]
fn close_browser_sync(_browser: &str) -> Result<bool> {
    Err(AppError::Unsupported("从浏览器导入目前只支持 Windows"))
}

/// 解密密钥在 Local State 里，由 Windows 的 DPAPI 按当前用户加密存放
#[cfg(windows)]
fn aes_key(user_data: &Path) -> Option<Vec<u8>> {
    let raw = std::fs::read_to_string(user_data.join("Local State")).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let encoded = value.pointer("/os_crypt/encrypted_key")?.as_str()?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
    let wrapped = bytes.strip_prefix(b"DPAPI")?;
    dpapi_decrypt(wrapped).ok().filter(|key| key.len() == 32)
}

#[cfg(windows)]
fn dpapi_decrypt(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB, CryptUnprotectData};

    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(AppError::Internal("DPAPI 解密失败（需要以同一个 Windows 用户运行）".into()));
    }
    let plain = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_suffixes() {
        // 登录 Cookie 存在主域上：BDUSS 在 .baidu.com，夸克的会话在 .quark.cn
        assert!(kind_for_host("baidu.com").is_some_and(|(k, _)| k == DriveKind::Baidu));
        assert!(kind_for_host(".baidu.com").is_some_and(|(k, _)| k == DriveKind::Baidu));
        assert!(kind_for_host("pan.baidu.com").is_some_and(|(k, _)| k == DriveKind::Baidu));
        assert!(kind_for_host("115.com").is_some_and(|(k, _)| k == DriveKind::Pan115));
        assert!(kind_for_host(".115.com").is_some());
        assert!(kind_for_host("quark.cn").is_some_and(|(k, _)| k == DriveKind::Quark));
        assert!(kind_for_host("drive.uc.cn").is_some_and(|(k, _)| k == DriveKind::Uc));
        assert!(kind_for_host("yun.139.com").is_some_and(|(k, _)| k == DriveKind::C139));
        // 相似域名不能误命中
        assert!(kind_for_host("evil115.com").is_none());
        assert!(kind_for_host("notbaidu.com").is_none());
        assert!(kind_for_host("baidu.com.evil.cn").is_none());
        assert!(kind_for_host("example.com").is_none());
    }

    #[test]
    fn expiry_check() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        // 0 是会话 Cookie
        assert!(!expired(Some(0)));
        assert!(!expired(None));
        // Chrome 纪元（1601）转 Unix：未来的没过期，昨天的过期
        let valid = (now + 11_644_473_600 + 60) * 1_000_000;
        assert!(!expired(Some(valid)));
        let stale = (now + 11_644_473_600 - 60) * 1_000_000;
        assert!(expired(Some(stale)));
    }

    #[test]
    fn grouping_keeps_domain_order_and_gates_required() {
        let rows = vec![
            CookieRow { kind: DriveKind::Uc, host: "drive.uc.cn".into(), name: "a".into(), value: "1".into() },
            CookieRow { kind: DriveKind::Baidu, host: ".baidu.com".into(), name: "BDUSS".into(), value: "x".into() },
            // UC 只有 __pus 没有 __puus：缺必需凭据，不出条目
            CookieRow { kind: DriveKind::Uc, host: "drive.uc.cn".into(), name: "__pus".into(), value: "p".into() },
        ];
        let (entries, notes) = group_by_kind("Edge", "Default", rows, 2);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, DriveKind::Baidu);
        assert_eq!(entries[0].cookie, "BDUSS=x");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("__puus"));
    }

    #[test]
    fn cookie_header_targets_api_host() {
        // 实测场景：STOKEN 在 kuku / pan / passport 三个子域各有一份不同值；
        // 请求头必须只带 pan.baidu.com 能收到的那份，否则百度不认
        let rows = vec![
            CookieRow { kind: DriveKind::Baidu, host: ".kuku.baidu.com".into(), name: "STOKEN".into(), value: "kuku".into() },
            CookieRow { kind: DriveKind::Baidu, host: ".pan.baidu.com".into(), name: "STOKEN".into(), value: "pan".into() },
            CookieRow { kind: DriveKind::Baidu, host: ".passport.baidu.com".into(), name: "STOKEN".into(), value: "pass".into() },
            CookieRow { kind: DriveKind::Baidu, host: ".baidu.com".into(), name: "BDUSS".into(), value: "bd".into() },
            CookieRow { kind: DriveKind::Baidu, host: ".baidu.com".into(), name: "BAIDUID".into(), value: "domain".into() },
            // www.baidu.com 的 host 专属 Cookie 不会随对 pan.baidu.com 的请求发送
            CookieRow { kind: DriveKind::Baidu, host: "www.baidu.com".into(), name: "BAIDUID".into(), value: "www".into() },
        ];
        let (entries, notes) = group_by_kind("Edge", "Default", rows, 0);
        assert!(notes.is_empty());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, DriveKind::Baidu);
        assert_eq!(entries[0].cookie, "STOKEN=pan; BDUSS=bd; BAIDUID=domain");
        assert_eq!(entries[0].credentials.get("cookie").map(String::as_str), Some(entries[0].cookie.as_str()));
    }

    #[test]
    fn required_gate_skips_junk_115() {
        // 用户实测场景：浏览器只留了 115 的未登录杂项 Cookie（没有 UID/CID/SEID），
        // 旧逻辑照样拼条目，导入时驱动报「Cookie 里没有 UID」
        let rows = vec![
            CookieRow { kind: DriveKind::Pan115, host: ".115.com".into(), name: "_c_WBKFRo".into(), value: "j1".into() },
            CookieRow { kind: DriveKind::Pan115, host: ".115.com".into(), name: "USERSESSIONID".into(), value: "j2".into() },
        ];
        let (entries, notes) = group_by_kind("Edge", "Default", rows, 0);
        assert!(entries.is_empty());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("UID"));
        assert!(notes[0].contains("115"));
    }

    #[test]
    fn entry_identity_matching() {
        let baidu_rows = vec![CookieRow {
            kind: DriveKind::Baidu,
            host: ".baidu.com".into(),
            name: "BDUSS".into(),
            value: "bduss-1".into(),
        }];
        let (entries, _) = group_by_kind("Edge", "Default", baidu_rows, 0);
        assert_eq!(entry_identity(&entries[0]).as_deref(), Some("bduss-1"));

        // 夸克身份优先 b-user-id，缺了退 __pus（__puus 会轮换，不参与）
        let quark_rows = vec![
            CookieRow { kind: DriveKind::Quark, host: ".quark.cn".into(), name: "__pus".into(), value: "pus".into() },
            CookieRow { kind: DriveKind::Quark, host: ".quark.cn".into(), name: "__puus".into(), value: "puus".into() },
        ];
        let (entries, _) = group_by_kind("Edge", "Default", quark_rows, 0);
        assert_eq!(entry_identity(&entries[0]).as_deref(), Some("pus"));

        // 令牌条目用 userId（不随刷新轮换），没有才退刷新令牌
        let mut credentials = BTreeMap::new();
        credentials.insert("refreshToken".to_owned(), "rt".to_owned());
        credentials.insert("userId".to_owned(), "u1".to_owned());
        let token = BrowserCookieEntry {
            browser: "Edge".into(),
            profile: "Default".into(),
            kind: DriveKind::Alipan,
            source: "token".into(),
            cookie: String::new(),
            names: Vec::new(),
            credentials,
            undecryptable: 0,
        };
        assert_eq!(entry_identity(&token).as_deref(), Some("u1"));
    }

    #[test]
    fn dedupe_by_cookie_content() {
        let entry = |browser: &str| {
            let mut credentials = BTreeMap::new();
            credentials.insert("cookie".to_owned(), "BDUSS=x".to_owned());
            BrowserCookieEntry {
                browser: browser.into(),
                profile: "Default".into(),
                kind: DriveKind::Baidu,
                source: "cookie".into(),
                cookie: "BDUSS=x".into(),
                names: vec!["BDUSS".into()],
                credentials,
                undecryptable: 0,
            }
        };
        let kept = dedupe(vec![entry("Chrome"), entry("Edge"), entry("Chrome")]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].browser, "Chrome");
    }

    #[test]
    fn ls_value_and_key_decoding() {
        // 0x01 前缀是 UTF-8 文本，0x00 前缀是 UTF-16LE 文本（本机浏览器实测）
        let mut value = vec![0x01];
        value.extend_from_slice(b"{\"a\":1}");
        assert_eq!(decode_ls_value(&value).as_deref(), Some("{\"a\":1}"));
        let mut utf16 = vec![0x00];
        utf16.extend_from_slice("{".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>().as_slice());
        assert_eq!(decode_ls_value(&utf16).as_deref(), Some("{"));
        // key：`_` + origin + 0x00 + 0x01 + 键名
        let mut key = b"_https://www.alipan.com\x00\x01token".to_vec();
        let (origin, name) = decode_ls_key(&key).expect("decode");
        assert_eq!((origin.as_str(), name.as_str()), ("https://www.alipan.com", "token"));
        key[0] = b'x';
        assert!(decode_ls_key(&key).is_none());
        // 非 http 的 origin 不是网页数据
        key[0] = b'_';
        key[3] = b'X';
        assert!(decode_ls_key(&key).is_none());
    }

    #[test]
    fn ls_credentials_extraction() {
        // 阿里云盘：token 键的 JSON 里取 refresh_token + device_id
        let mut values = BTreeMap::new();
        values
            .insert("token".to_owned(), r#"{"refresh_token":"rft","device_id":"dev1","access_token":"x"}"#.to_owned());
        let (kind, creds) = ls_credentials("https://www.alipan.com", &values).expect("alipan");
        assert_eq!(kind, DriveKind::Alipan);
        assert_eq!(creds.get("refreshToken").map(String::as_str), Some("rft"));
        assert_eq!(creds.get("deviceId").map(String::as_str), Some("dev1"));
        // 迅雷：credentials_<clientId> 的 JSON + 同源 deviceid
        let mut values = BTreeMap::new();
        values
            .insert("credentials_Xqp0kJBXWhwaTpB6".to_owned(), r#"{"refresh_token":"xlr"}"#.to_owned());
        values.insert("deviceid".to_owned(), "wdi10.abc".to_owned());
        let (kind, creds) = ls_credentials("https://pan.xunlei.com", &values).expect("xunlei");
        assert_eq!(kind, DriveKind::Xunlei);
        assert_eq!(creds.get("refreshToken").map(String::as_str), Some("xlr"));
        assert_eq!(creds.get("deviceId").map(String::as_str), Some("wdi10.abc"));
        // 没有 refresh_token 的登录态不认
        let mut values = BTreeMap::new();
        values.insert("token".to_owned(), r#"{"access_token":"x"}"#.to_owned());
        assert!(ls_credentials("https://www.alipan.com", &values).is_none());
        // 其他 origin 不认
        assert!(ls_credentials("https://example.com", &BTreeMap::new()).is_none());
    }

    #[test]
    fn ls_entries_pick_best_origin() {
        let build = |origin: &str, token: &str| {
            let mut values = BTreeMap::new();
            values.insert("token".to_owned(), format!(r#"{{"refresh_token":"{token}"}}"#));
            LsOrigin { origin: origin.to_owned(), values }
        };
        let entries = ls_entries(
            "Edge",
            "Default",
            vec![
                build("https://auth.alipan.com", "auth-token"),
                build("https://www.alipan.com", "www-token"),
                // pan.xunlei.com 只有 token 键没有 credentials_ 键，认不出迅雷
                build("https://pan.xunlei.com", "not-xunlei"),
            ],
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, DriveKind::Alipan);
        assert_eq!(entries[0].source, "token");
        assert_eq!(entries[0].cookie, "");
        assert_eq!(entries[0].credentials.get("refreshToken").map(String::as_str), Some("www-token"));
    }

    #[test]
    fn cdp_rows_filtering() {
        let cookie = |name: &str, value: &str, domain: &str, expires: f64| CdpCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            expires,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as f64;
        let rows = cdp_cookie_rows(&[
            cookie("BDUSS", "v1", ".baidu.com", 0.0),          // 会话 Cookie 保留
            cookie("STOKEN", "", ".baidu.com", now + 60.0),    // 空值丢弃
            cookie("ydrain", "old", ".baidu.com", now - 60.0), // 过期失效丢弃
            cookie("Ckp", "v2", "pan.baidu.com", now + 60.0),  // 子域命中
            cookie("session", "v3", ".quark.cn", now + 60.0),
            cookie("other", "v4", ".example.com", now + 60.0), // 非网盘域名丢弃
        ]);
        assert_eq!(rows.len(), 3);
        let baidu = rows.iter().filter(|r| r.kind == DriveKind::Baidu).count();
        let quark = rows.iter().filter(|r| r.kind == DriveKind::Quark).count();
        assert_eq!((baidu, quark), (2, 1));
    }

    #[test]
    fn v10_value_roundtrip_with_fingerprint() {
        use aes_gcm::aead::Aead;
        let key = [7u8; 32];
        let key_vec = key.to_vec();
        let iv = [9u8; 12];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let host = ".baidu.com";
        // Schema 24+：明文 = SHA256(host_key) + 值
        let mut plain = Sha256::digest(host.as_bytes()).to_vec();
        plain.extend_from_slice(b"BDUSS-VALUE");
        let mut encrypted = b"v10".to_vec();
        encrypted.extend_from_slice(&iv);
        encrypted.extend_from_slice(&cipher.encrypt(Nonce::from_slice(&iv), plain.as_slice()).unwrap());
        assert_eq!(decrypt_value(Some(&encrypted), host, Some(&key_vec)).as_deref(), Some("BDUSS-VALUE"));
        // 指纹对不上（跨站拷贝的密文）解不出值
        assert_eq!(decrypt_value(Some(&encrypted), ".quark.cn", Some(&key_vec)).as_deref(), None);
        // 老数据没有指纹：整段明文就是值
        let mut legacy = b"v10".to_vec();
        legacy.extend_from_slice(&iv);
        legacy.extend_from_slice(&cipher.encrypt(Nonce::from_slice(&iv), b"legacy-value".as_slice()).unwrap());
        assert_eq!(decrypt_value(Some(&legacy), host, Some(&key_vec)).as_deref(), Some("legacy-value"));
        // 错误的密钥解不出
        assert_eq!(decrypt_value(Some(&encrypted), host, Some(&vec![8u8; 32])).as_deref(), None);
        assert_eq!(decrypt_value(Some(&encrypted), host, None).as_deref(), None);
    }

    #[test]
    fn parse_cdp_response() {
        let result: Value = serde_json::from_str(
            r#"{"cookies":[{"name":"BDUSS","value":"abc","domain":".baidu.com","expires":0}]}"#,
        )
        .unwrap();
        let cookies = parse_cdp_cookies(result);
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "BDUSS");
        // 没有 cookies 键的响应返回空列表，不报错
        assert!(parse_cdp_cookies(serde_json::json!({})).is_empty());
    }
}
