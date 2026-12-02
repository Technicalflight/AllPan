//! 集中盘：把选中的网盘挂到一个 HTTP 服务下，用 REST（/api）和 WebDAV（/dav）对外提供。
//! 根目录下每个网盘一个文件夹；往根目录写文件时按负载均衡策略挑网盘，失败或空间不够就换下一个。
//! 除了 /api/health，所有接口都要带访问密钥：Bearer 请求头、Basic 认证的密码（用户名随意），
//! 或者查询参数 key。

mod api;
pub mod commands;
mod dav;
mod mcp;
mod ops;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use base64::Engine;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::accounts::DriveManager;
use crate::drive::{Drive, DriveFile};
use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

const CONFIG_FILE: &str = "hub.json";
const DEFAULT_PORT: u16 = 8899;
/// 目录列表缓存多久；集中盘自己的写操作会立即清掉对应网盘的缓存
const CACHE_TTL: Duration = Duration::from_secs(20);
const CACHE_LIMIT: usize = 4000;
/// 重启服务时旧的监听可能还没释放，重试几次
const BIND_RETRIES: u32 = 10;

/// 路径段、文件名做百分号编码时保留的字符
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Strategy {
    /// 剩余空间最多的优先
    #[default]
    MostFree,
    /// 按成员顺序轮流
    RoundRobin,
    /// 按权重比例随机挑
    Weighted,
    /// 排在最前的优先，写不进去再依次换
    Primary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubMember {
    pub drive_id: String,
    #[serde(default)]
    pub enabled: bool,
    /// 根目录里显示的文件夹名，空则用网盘名称
    #[serde(default)]
    pub alias: String,
    /// 按权重分配时用，0 表示不参与自动分配
    #[serde(default = "one")]
    pub weight: u32,
}

fn one() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HubConfig {
    pub auto_start: bool,
    pub bind: String,
    pub port: u16,
    /// 是否接受只读密钥；关掉后只有管理员密钥能用
    pub reader_enabled: bool,
    pub strategy: Strategy,
    /// true 时所有已登录网盘都加入（之后新加的也会加入），members 只提供别名、权重和顺序
    pub include_all: bool,
    /// 顺序就是成员顺序（轮询、主盘优先按这个顺序）
    pub members: Vec<HubMember>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            auto_start: false,
            bind: "0.0.0.0".into(),
            port: DEFAULT_PORT,
            // 默认关：集中盘首次开启不应让局域网内任意设备凭可猜测的存在性
            // 浏览全部网盘。要共享时在设置里显式打开并分发只读密钥
            reader_enabled: false,
            strategy: Strategy::MostFree,
            include_all: true,
            members: Vec::new(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    running: bool,
    /// 可以访问的地址；监听 0.0.0.0 时包含本机和局域网地址
    urls: Vec<String>,
    error: Option<String>,
}

/// 访问密钥对应的权限
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// 所有操作
    Admin,
    /// 只能浏览和下载
    Reader,
}

/// 两把密钥存在系统凭据管理器里，不写进 hub.json
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubKeys {
    admin_key: String,
    reader_key: String,
}

struct Running {
    cancel: CancellationToken,
    bind: String,
    port: u16,
}

/// 根目录下的一个网盘文件夹
#[derive(Clone, Debug)]
struct Mount {
    name: String,
    drive_id: String,
    root_fid: String,
    weight: u32,
    used: u64,
    total: u64,
}

impl Mount {
    /// 容量未知时为 None
    fn free(&self) -> Option<u64> {
        (self.total > 0).then(|| self.total.saturating_sub(self.used))
    }

    fn fits(&self, size: u64) -> bool {
        self.free().is_none_or(|free| free >= size)
    }
}

enum Node {
    Root,
    Mount(Mount),
    Entry { mount: Mount, parent_fid: String, file: DriveFile },
}

enum Dir {
    Root,
    In { mount: Mount, fid: String },
}

/// 接口返回的文件条目
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    name: String,
    path: String,
    is_dir: bool,
    size: Option<u64>,
    /// 本地时间 "YYYY-MM-DD HH:mm"
    modified: Option<String>,
    /// 所在网盘文件夹的名字，根目录本身为 None
    drive: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Move,
    Copy,
}

#[derive(Debug)]
struct HubError {
    status: StatusCode,
    message: String,
}

type HubResult<T> = std::result::Result<T, HubError>;

impl HubError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    fn not_found(path: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, format!("找不到 {path}"))
    }
}

impl From<AppError> for HubError {
    fn from(e: AppError) -> Self {
        let status = match &e {
            AppError::Invalid(_) => StatusCode::BAD_REQUEST,
            AppError::DriveNotFound(_) => StatusCode::NOT_FOUND,
            AppError::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            AppError::Auth(_) | AppError::Api(_) | AppError::Network(_) | AppError::SmsRequired(_) => {
                StatusCode::BAD_GATEWAY
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        // 上游错误体可能带内部跳转地址/会话回显：回给局域网客户端前截断
        let message = e.to_string().chars().take(300).collect::<String>();
        Self::new(status, message)
    }
}

impl IntoResponse for HubError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "code": self.status.as_u16(), "message": self.message }))).into_response()
    }
}

/// （网盘 ID，目录 fid）→（缓存时间，目录内容）
type ListCache = HashMap<(String, String), (Instant, Arc<Vec<DriveFile>>)>;

pub struct Hub {
    app: AppHandle,
    path: PathBuf,
    /// 上传内容先落到这里，再交给网盘
    tmp_dir: PathBuf,
    config: Mutex<HubConfig>,
    keys: Mutex<HubKeys>,
    cache: Mutex<ListCache>,
    /// 轮询策略的游标
    turn: AtomicUsize,
    /// 下载转发用；不设总超时，大文件要传很久
    http: reqwest::Client,
    server: Mutex<Option<Running>>,
    last_error: Mutex<Option<String>>,
}

impl Hub {
    pub fn new(app: AppHandle, data_dir: &Path) -> Result<Arc<Self>> {
        let path = data_dir.join(CONFIG_FILE);
        let raw = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let config: HubConfig = raw
            .as_deref()
            .map(|bytes| {
                serde_json::from_slice(bytes).unwrap_or_else(|e| {
                    eprintln!("[allpan] 集中盘配置读取失败，改用默认配置：{e}");
                    HubConfig::default()
                })
            })
            .unwrap_or_default();
        // 旧版本只有一把密钥，明文存在 hub.json 的 accessKey 里：沿用为管理员密钥，已连接的客户端不用改
        let legacy = raw
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
            .and_then(|v| v.get("accessKey").and_then(Value::as_str).map(str::to_owned))
            .filter(|k| k.len() >= 32);
        // 上次异常退出留下的临时文件直接清掉
        let tmp_dir = data_dir.join("hub-tmp");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(crate::drive::redirect_policy())
            .build()?;
        let keys = load_keys(legacy.clone());
        let hub = Self {
            app,
            path,
            tmp_dir,
            config: Mutex::new(config.clone()),
            keys: Mutex::new(keys),
            cache: Mutex::default(),
            turn: AtomicUsize::new(0),
            http,
            server: Mutex::default(),
            last_error: Mutex::default(),
        };
        if legacy.is_some() {
            // 重写一遍配置，把明文密钥从文件里去掉
            hub.persist(&config)?;
        }
        Ok(Arc::new(hub))
    }

    pub fn config(&self) -> HubConfig {
        self.config.lock().expect("hub config").clone()
    }

    /// 保存配置；服务在运行且监听地址或端口变了就重启
    pub async fn save(self: &Arc<Self>, mut next: HubConfig) -> Result<HubConfig> {
        next.bind = next.bind.trim().to_owned();
        next.bind
            .parse::<IpAddr>()
            .map_err(|_| AppError::Invalid("监听地址必须是 IP，例如 0.0.0.0 或 127.0.0.1".into()))?;
        if next.port == 0 {
            return Err(AppError::Invalid("端口不能为 0".into()));
        }
        let mut seen = HashSet::new();
        next.members.retain(|m| seen.insert(m.drive_id.clone()));
        for member in &mut next.members {
            member.alias = clean_name(&member.alias);
            member.weight = member.weight.min(100);
        }
        self.persist(&next)?;
        let restart = {
            let server = self.server.lock().expect("hub server");
            server.as_ref().is_some_and(|r| r.bind != next.bind || r.port != next.port)
        };
        *self.config.lock().expect("hub config") = next.clone();
        if restart {
            self.start().await?;
        }
        Ok(next)
    }

    pub fn keys(&self) -> HubKeys {
        self.keys.lock().expect("hub keys").clone()
    }

    /// 每次请求现取密钥，换了立即生效，不用重启服务
    pub fn reset_key(&self, role: Role) -> Result<HubKeys> {
        let mut next = self.keys();
        match role {
            Role::Admin => next.admin_key = new_key(),
            Role::Reader => next.reader_key = new_key(),
        }
        save_keys(&next)?;
        *self.keys.lock().expect("hub keys") = next.clone();
        Ok(next)
    }

    fn persist(&self, config: &HubConfig) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(config)?)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn start_if_enabled(self: &Arc<Self>) {
        if !self.config().auto_start {
            return;
        }
        let hub = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            if let Err(e) = hub.start().await {
                eprintln!("[allpan] 集中盘自动启动失败：{e}");
            }
        });
    }

    pub async fn start(self: &Arc<Self>) -> Result<HubStatus> {
        self.stop();
        let config = self.config();
        let ip: IpAddr = config.bind.parse().map_err(|_| AppError::Invalid("监听地址无效".into()))?;
        let addr = SocketAddr::new(ip, config.port);
        let mut attempt = 0;
        let listener = loop {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => break listener,
                Err(_) if attempt < BIND_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => {
                    let message = format!("无法监听 {}:{}（端口可能被占用）：{e}", config.bind, config.port);
                    *self.last_error.lock().expect("hub error") = Some(message.clone());
                    return Err(AppError::Invalid(message));
                }
            }
        };
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let hub = Arc::clone(self);
        let app = router(Arc::clone(self));
        tauri::async_runtime::spawn(async move {
            let served = axum::serve(listener, app).with_graceful_shutdown(async move { stop.cancelled().await }).await;
            if let Err(e) = served {
                eprintln!("[allpan] 集中盘服务异常退出：{e}");
                *hub.last_error.lock().expect("hub error") = Some(format!("服务异常退出：{e}"));
            }
        });
        *self.server.lock().expect("hub server") = Some(Running { cancel, bind: config.bind.clone(), port: config.port });
        *self.last_error.lock().expect("hub error") = None;
        eprintln!("[allpan] 集中盘已启动：{addr}");
        Ok(self.status())
    }

    pub fn stop(&self) -> HubStatus {
        if let Some(running) = self.server.lock().expect("hub server").take() {
            running.cancel.cancel();
        }
        self.status()
    }

    pub fn status(&self) -> HubStatus {
        let server = self.server.lock().expect("hub server");
        HubStatus {
            running: server.is_some(),
            urls: server.as_ref().map(|r| addresses(&r.bind, r.port)).unwrap_or_default(),
            error: self.last_error.lock().expect("hub error").clone(),
        }
    }

    /// 请求带的密钥是哪一把；都不是返回 None
    fn role_of(&self, headers: &HeaderMap, uri: &Uri) -> Option<Role> {
        let presented = presented_key(headers, uri)?;
        let keys = self.keys();
        if same(&presented, &keys.admin_key) {
            return Some(Role::Admin);
        }
        let reader_enabled = self.config.lock().expect("hub config").reader_enabled;
        (reader_enabled && same(&presented, &keys.reader_key)).then_some(Role::Reader)
    }

    /// 成员网盘，按成员顺序；文件夹名重复时自动加后缀
    fn mounts(&self) -> Vec<Mount> {
        let accounts = self.app.state::<DriveManager>().list();
        let config = self.config();
        let mut ordered = Vec::new();
        for member in config.members.iter().filter(|m| config.include_all || m.enabled) {
            if let Some(account) = accounts.iter().find(|a| a.id == member.drive_id) {
                ordered.push((account, Some(member)));
            }
        }
        if config.include_all {
            for account in &accounts {
                if !config.members.iter().any(|m| m.drive_id == account.id) {
                    ordered.push((account, None));
                }
            }
        }
        let mut names = HashSet::new();
        ordered
            .into_iter()
            .map(|(account, member)| {
                let alias = member.map(|m| m.alias.clone()).filter(|s| !s.is_empty());
                let mut base = alias.unwrap_or_else(|| clean_name(&account.name));
                if base.is_empty() {
                    base.clone_from(&account.id);
                }
                let mut name = base.clone();
                let mut n = 2;
                while !names.insert(name.clone()) {
                    name = format!("{base} ({n})");
                    n += 1;
                }
                Mount {
                    name,
                    drive_id: account.id.clone(),
                    root_fid: account.root_fid.to_owned(),
                    weight: member.map_or(1, |m| m.weight),
                    used: account.used,
                    total: account.total,
                }
            })
            .collect()
    }

    async fn drive(&self, id: &str) -> HubResult<Arc<dyn Drive>> {
        Ok(self.app.state::<DriveManager>().drive(id).await?)
    }

    async fn children(&self, mount: &Mount, fid: &str) -> HubResult<Arc<Vec<DriveFile>>> {
        let cache_key = (mount.drive_id.clone(), fid.to_owned());
        let cached = self
            .cache
            .lock()
            .expect("hub cache")
            .get(&cache_key)
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, list)| Arc::clone(list));
        if let Some(list) = cached {
            return Ok(list);
        }
        let list = Arc::new(self.drive(&mount.drive_id).await?.list(fid).await?);
        let mut cache = self.cache.lock().expect("hub cache");
        if cache.len() >= CACHE_LIMIT {
            cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
            if cache.len() >= CACHE_LIMIT {
                cache.clear();
            }
        }
        cache.insert(cache_key, (Instant::now(), Arc::clone(&list)));
        Ok(list)
    }

    async fn find_child(&self, mount: &Mount, fid: &str, name: &str) -> HubResult<Option<DriveFile>> {
        Ok(self.children(mount, fid).await?.iter().find(|f| f.name == name).cloned())
    }

    /// 有些网盘移动、改名后 fid 会变（百度按路径），所以整个网盘的缓存一起清
    fn invalidate(&self, drive_id: &str) {
        self.cache.lock().expect("hub cache").retain(|(id, _), _| id != drive_id);
    }
}

fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/api/me", get(api::me))
        .route("/api/drives", get(api::drives))
        .route("/api/fs/share", post(api::share))
        .route("/api/fs/list", get(api::list))
        .route("/api/fs/get", get(api::stat))
        .route("/api/fs/mkdir", post(api::mkdir))
        .route("/api/fs/rename", post(api::rename))
        .route("/api/fs/move", post(api::move_files))
        .route("/api/fs/copy", post(api::copy_files))
        .route("/api/fs/delete", post(api::delete))
        // 上传是流式写盘的，单独不限请求体大小；其余 JSON 端点保持 axum
        // 默认 2MB 上限（曾全局 disable，局域网设备可用数 GB body 打内存）
        .route("/api/fs/upload", put(api::upload).post(api::upload).layer(DefaultBodyLimit::disable()))
        .route("/api/fs/download", get(api::download))
        .route("/api/fs/link", get(api::link))
        .route("/api/quota", get(api::quota))
        .route("/api/share/list", get(api::share_list))
        .route("/api/share/cancel", post(api::share_cancel))
        .route("/api/trash/list", get(api::trash_list))
        .route("/api/trash/restore", post(api::trash_restore))
        .route("/dav", any(dav::handle))
        .route("/dav/", any(dav::handle))
        .route("/dav/{*path}", any(dav::handle))
        // AI 客户端用的 MCP；工具按密钥权限过滤，所以只读密钥也能连
        .route("/mcp", any(mcp::handle))
        .layer(middleware::from_fn_with_state(Arc::clone(&hub), auth))
        // 加在鉴权层之后，不需要密钥，给客户端探测服务用
        .route("/api/health", get(|| async { Json(json!({ "ok": true, "name": "AllPan" })) }))
        .with_state(hub)
}

async fn auth(State(hub): State<Arc<Hub>>, mut req: Request, next: Next) -> Response {
    if let Some(role) = hub.role_of(req.headers(), req.uri()) {
        let write = needs_admin(req.method(), req.uri().path());
        if write && role == Role::Reader {
            return HubError::forbidden("只读密钥只能浏览和下载，修改需要管理员密钥").into_response();
        }
        if write && cross_site(req.headers()) {
            return HubError::forbidden("拒绝来自其他网站的修改请求").into_response();
        }
        req.extensions_mut().insert(role);
        return next.run(req).await;
    }
    let mut response = HubError::new(StatusCode::UNAUTHORIZED, "缺少访问密钥或密钥错误").into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"AllPan\", charset=\"UTF-8\""));
    response
}

/// 请求带的密钥：Bearer 请求头、Basic 认证的密码（WebDAV 客户端用，用户名随意）或查询参数 key
fn presented_key(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    if let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(bearer) = value.strip_prefix("Bearer ") {
            return Some(bearer.trim().to_owned()).filter(|k| !k.is_empty());
        }
        if let Some(basic) = value.strip_prefix("Basic ") {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(basic.trim())
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())?;
            return decoded.split_once(':').map(|(_, p)| p.to_owned()).filter(|k| !k.is_empty());
        }
    }
    Query::<HashMap<String, String>>::try_from_uri(uri)
        .ok()
        .and_then(|Query(query)| query.get("key").cloned())
        .filter(|k| !k.is_empty())
}

/// 只读密钥能用的：WebDAV 的读方法，REST 的查询和下载；其余都要管理员密钥
fn needs_admin(method: &Method, path: &str) -> bool {
    if path == "/dav" || path.starts_with("/dav/") {
        return !matches!(method.as_str(), "OPTIONS" | "PROPFIND" | "GET" | "HEAD");
    }
    // /mcp 在工具层自己按权限拦
    !matches!(
        path,
        "/api/me" | "/api/drives" | "/api/quota" | "/api/fs/list" | "/api/fs/get" | "/api/fs/download" | "/api/fs/link" | "/mcp"
    )
}

/// 浏览器带着缓存的登录信息跨站发请求时会带 Origin：和本服务不同源就拒绝修改，防止别的网站借用登录
fn cross_site(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    origin.split_once("://").map(|(_, rest)| rest) != Some(host)
}

/// 系统凭据管理器里的条目名，和网盘账号 ID（"类型-随机串"）不会撞
const KEYS_ACCOUNT: &str = "hub-keys";

fn load_keys(legacy: Option<String>) -> HubKeys {
    let stored = match secrets::load(KEYS_ACCOUNT) {
        Ok(map) => Some(map),
        // 还没生成过
        Err(AppError::Auth(_)) => None,
        Err(e) => {
            eprintln!("[allpan] 读取集中盘密钥失败，重新生成：{e}");
            None
        }
    };
    let get = |name: &str| stored.as_ref().and_then(|m| m.get(name)).filter(|k| k.len() >= 32).cloned();
    let keys = HubKeys {
        admin_key: get("admin").or(legacy).unwrap_or_else(new_key),
        reader_key: get("reader").unwrap_or_else(new_key),
    };
    let unchanged = stored.as_ref().is_some_and(|m| {
        m.get("admin") == Some(&keys.admin_key) && m.get("reader") == Some(&keys.reader_key)
    });
    if !unchanged && let Err(e) = save_keys(&keys) {
        eprintln!("[allpan] 保存集中盘密钥失败，重启后会变：{e}");
    }
    keys
}

fn save_keys(keys: &HubKeys) -> Result<()> {
    let mut map = Credentials::new();
    map.insert("admin".into(), keys.admin_key.clone());
    map.insert("reader".into(), keys.reader_key.clone());
    secrets::save(KEYS_ACCOUNT, &map)
}

/// 比较耗时和内容无关，防止逐位猜密钥
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 64 位十六进制；v4 UUID 来自系统随机数
fn new_key() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn addresses(bind: &str, port: u16) -> Vec<String> {
    let Ok(ip) = bind.parse::<IpAddr>() else { return Vec::new() };
    if !ip.is_unspecified() {
        return vec![url_for(ip, port)];
    }
    let mut urls = vec![format!("http://127.0.0.1:{port}")];
    if let Some(lan) = lan_ip() {
        urls.push(url_for(lan, port));
    }
    urls
}

fn url_for(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

/// UDP connect 不发包，只是让系统选出访问外网用的网卡，拿它的地址当局域网地址
fn lan_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// "/a//b/" 拆成 ["a", "b"]；不允许 ..
fn segments(path: &str) -> HubResult<Vec<String>> {
    let mut out = Vec::new();
    for seg in path.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => return Err(HubError::bad("路径里不能有 ..")),
            s => out.push(s.to_owned()),
        }
    }
    Ok(out)
}

fn normalize(path: &str) -> HubResult<String> {
    Ok(format!("/{}", segments(path)?.join("/")))
}

/// 拆成（父目录，名字）
fn split_parent(path: &str) -> HubResult<(String, String)> {
    let mut segs = segments(path)?;
    let name = segs.pop().ok_or_else(|| HubError::bad("路径不能是根目录"))?;
    Ok((format!("/{}", segs.join("/")), name))
}

fn join_path(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    format!("{dir}/{name}")
}

fn clean_name(name: &str) -> String {
    name.trim().replace(['/', '\\'], "_")
}

fn file_name(name: &str) -> HubResult<&str> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        return Err(HubError::bad("名称不能为空"));
    }
    if name.contains(['/', '\\']) {
        return Err(HubError::bad("名称不能包含 / 或 \\"));
    }
    Ok(name)
}

fn mount_item(mount: &Mount) -> Item {
    Item {
        name: mount.name.clone(),
        path: join_path("/", &mount.name),
        is_dir: true,
        size: None,
        modified: None,
        drive: Some(mount.name.clone()),
    }
}

fn file_item(dir: &str, mount: &Mount, file: &DriveFile) -> Item {
    Item {
        name: file.name.clone(),
        path: join_path(dir, &file.name),
        is_dir: file.is_dir,
        size: if file.is_dir { None } else { file.size },
        modified: file.time.clone(),
        drive: Some(mount.name.clone()),
    }
}

fn mime_for(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "txt" | "md" | "log" | "ini" | "conf" | "ass" | "ssa" => "text/plain; charset=utf-8",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        _ => "application/octet-stream",
    }
}

fn disposition(name: &str) -> String {
    format!("attachment; filename*=UTF-8''{}", utf8_percent_encode(name, SEGMENT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_permissions() {
        let propfind = Method::from_bytes(b"PROPFIND").unwrap();
        assert!(!needs_admin(&Method::GET, "/dav/a/b.txt"));
        assert!(!needs_admin(&propfind, "/dav/"));
        assert!(!needs_admin(&Method::GET, "/api/fs/download"));
        assert!(!needs_admin(&Method::GET, "/api/fs/list"));
        for (method, path) in [
            (Method::PUT, "/dav/a.txt"),
            (Method::POST, "/dav/a/"),
            (Method::DELETE, "/dav/a.txt"),
            (Method::POST, "/api/fs/share"),
            (Method::POST, "/api/fs/delete"),
            (Method::PUT, "/api/fs/upload"),
        ] {
            assert!(needs_admin(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn same_origin() {
        let headers = |origin: Option<&str>| {
            let mut map = HeaderMap::new();
            map.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8899"));
            if let Some(origin) = origin {
                map.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            }
            map
        };
        assert!(!cross_site(&headers(None)));
        assert!(!cross_site(&headers(Some("http://127.0.0.1:8899"))));
        assert!(cross_site(&headers(Some("https://evil.example"))));
        assert!(cross_site(&headers(Some("null"))));
    }

    #[test]
    fn keys_from_request() {
        let key = new_key();
        let mut map = HeaderMap::new();
        map.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {key}")).unwrap());
        assert_eq!(presented_key(&map, &Uri::from_static("/api/fs/list")).as_deref(), Some(key.as_str()));
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("anyone:{key}"));
        map.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Basic {basic}")).unwrap());
        assert_eq!(presented_key(&map, &Uri::from_static("/dav/")).as_deref(), Some(key.as_str()));
        let uri: Uri = format!("/api/fs/download?path=/a&key={key}").parse().unwrap();
        assert_eq!(presented_key(&HeaderMap::new(), &uri).as_deref(), Some(key.as_str()));
        assert!(presented_key(&HeaderMap::new(), &Uri::from_static("/dav/")).is_none());
    }
}
