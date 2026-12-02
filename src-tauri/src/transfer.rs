//! 传输队列。任务状态和进度通过 `transfer://update` 事件推给前端；
//! 队列定期保存到应用数据目录的 transfers.json，重启后恢复，未完成的任务恢复为暂停。
//!
//! 下载先写到 "{目标}.allpan.part"，完成后改名；继续时重新获取下载地址，
//! 用 Range 从已下载的位置接着下。
//! 上传由驱动实现（秒传、分片），驱动通过 checkpoint 交出续传信息，随队列一起保存。

use std::collections::HashSet;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::try_join_all;
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager};
use tokio::fs;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use chrono::Timelike;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::accounts::DriveManager;
use crate::drive::{DownloadLink, Drive, UploadCtx, UploadProgress, describe_failure};
use crate::error::{AppError, Result};

pub const EVENT: &str = "transfer://update";
const PART_SUFFIX: &str = ".allpan.part";
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
const SAVE_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_CONCURRENT: usize = 3;
const MAX_CONCURRENT: usize = 5;
/// 每段至少这么大，小文件少开连接；不到两段时用单连接下载
const SEGMENT_MIN_LEN: u64 = 8 * 1024 * 1024;
/// 每个文件默认的下载连接数，可在设置里调整
const DEFAULT_CONNECTIONS: usize = 8;
const MAX_CONNECTIONS: usize = 32;

/// 限速时段：在 [start, end) 分钟区间内用 window_kb 限速，其余时间用基础限速。
/// start > end 表示跨午夜区间（如 22:00 → 08:00）
#[derive(Clone, Copy)]
pub(crate) struct SpeedWindow {
    pub start_minute: u32,
    pub end_minute: u32,
    pub kb_per_sec: u64,
}

fn in_window(now: u32, start: u32, end: u32) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        now >= start && now < end
    } else {
        // 跨午夜
        now >= start || now < end
    }
}

/// 全局下载限速（令牌桶），所有下载任务、所有分段共用一个额度；limit 为 0 表示不限速
#[derive(Default)]
struct RateLimiter {
    /// 每秒字节数
    limit: AtomicU64,
    /// (剩余额度, 上次补充时间)；额度可以是负的，表示欠着、要等的量
    state: Mutex<Option<(f64, Instant)>>,
}

impl RateLimiter {
    fn set(&self, bytes_per_sec: u64) {
        self.limit.store(bytes_per_sec, Ordering::Relaxed);
        *self.state.lock().expect("limiter lock") = None;
    }

    /// 记下要写入的 n 字节，超出额度时等到补足。取消时立刻返回，交给下载循环去处理取消
    async fn acquire(&self, n: usize, token: &CancellationToken) {
        let limit = self.limit.load(Ordering::Relaxed);
        if limit == 0 {
            return;
        }
        let rate = limit as f64;
        let wait = {
            let mut state = self.state.lock().expect("limiter lock");
            let now = Instant::now();
            let (tokens, last) = state.get_or_insert((rate, now));
            // 桶容量是 1 秒的量，空闲久了也攒不出一大波突发
            *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * rate).min(rate);
            *last = now;
            *tokens -= n as f64;
            if *tokens < 0.0 { Duration::from_secs_f64(-*tokens / rate) } else { Duration::ZERO }
        };
        if !wait.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = token.cancelled() => {}
            }
        }
    }
}
/// 单段遇到断流、超时、5xx、429 时的重试次数，连接多了偶发失败更常见
const SEGMENT_RETRIES: u32 = 3;
const INTERRUPTED: &str = "下载连接中断";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Download,
    Upload,
    /// 跨盘转存：先下载到本地暂存区再传到目标盘
    Cross,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Waiting,
    Running,
    Paused,
    Done,
    Failed,
}

/// 与前端 TransferTask 对齐
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferTask {
    id: String,
    name: String,
    direction: Direction,
    drive_id: String,
    size: u64,
    transferred: u64,
    /// 字节每秒
    speed: u64,
    status: Status,
    /// 下载为保存路径，上传为本地源文件
    path: String,
    /// 上传的目标目录，完成后前端据此刷新
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_fid: Option<String>,
    /// 跨盘转存的源网盘名，前端展示「从 XX 盘」徽标
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_name: Option<String>,
    /// 上传前正在计算校验值，此时 transferred 是已校验的字节数
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hashing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// 完成时间，本地时间 "YYYY-MM-DD HH:mm"；传输历史按它排序。旧记录没有这个字段
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
}

/// 前端选中的文件或文件夹
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadItem {
    fid: String,
    name: String,
    is_dir: bool,
    size: Option<u64>,
}

// rename_all 只改变体名，字段名要靠 rename_all_fields
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Spec {
    Download {
        fid: String,
        dest: PathBuf,
        /// 分段下载的进度；None 表示单连接下载，进度就是 .part 的长度
        #[serde(default, skip_serializing_if = "Option::is_none")]
        segments: Option<Vec<Segment>>,
        /// 下载别人分享的文件时的分享会话
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share: Option<String>,
    },
    Upload {
        src: PathBuf,
        parent_fid: String,
        name: String,
        #[serde(default)]
        resume: Option<Value>,
    },
    /// 跨盘转存：源盘文件 → 本地暂存 → 目标盘。staging 里的完整文件意味着
    /// 下载段已完成（.part 成功改名），重试时跳过下载直接续传上传段
    Cross {
        source_drive: String,
        source_fid: String,
        target_drive: String,
        target_parent_fid: String,
        name: String,
        staging: PathBuf,
        /// 下载段的分段进度（暂存文件即下载的 dest）
        #[serde(default, skip_serializing_if = "Option::is_none")]
        segments: Option<Vec<Segment>>,
        /// 上传段的续传信息
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<Value>,
    },
}

impl Spec {
    fn local_path(&self) -> &Path {
        match self {
            Self::Download { dest, .. } => dest,
            Self::Upload { src, .. } => src,
            Self::Cross { staging, .. } => staging,
        }
    }
}

struct Entry {
    task: TransferTask,
    spec: Spec,
    /// 有值表示后台还有传输在跑，包括已暂停但还没停下来的
    cancel: Option<CancellationToken>,
}

/// 文件中的一段 [start, end)，done 是这段已写入的字节数
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Segment {
    start: u64,
    end: u64,
    done: u64,
}

impl Segment {
    fn len(&self) -> u64 {
        self.end - self.start
    }
}

struct SegmentState {
    segments: Vec<Segment>,
    mark_at: Instant,
    mark_done: u64,
}

impl SegmentState {
    fn total(&self) -> u64 {
        self.segments.iter().map(|s| s.done).sum()
    }
}

#[derive(Serialize)]
struct SavedRef<'a> {
    task: &'a TransferTask,
    spec: &'a Spec,
}

#[derive(Deserialize)]
struct Saved {
    task: TransferTask,
    spec: Spec,
}

struct Job {
    id: String,
    drive_id: String,
    spec: Spec,
    token: CancellationToken,
}

struct NewTask {
    label: String,
    size: u64,
    parent_fid: Option<String>,
    /// 跨盘转存时显示的源网盘名
    source_name: Option<String>,
    spec: Spec,
}

struct PendingDownload {
    fid: String,
    size: u64,
    dest: PathBuf,
}

struct Inner {
    /// 按添加顺序排队
    entries: Vec<Entry>,
    max_concurrent: usize,
    /// 每个文件的下载连接数上限，还会受驱动的 max_connections 和文件大小限制
    connections: usize,
}

impl Inner {
    fn get_mut(&mut self, id: &str) -> Result<&mut Entry> {
        self.entries
            .iter_mut()
            .find(|e| e.task.id == id)
            .ok_or_else(|| AppError::Invalid("找不到该传输任务".into()))
    }
}

pub struct TransferManager {
    app: AppHandle,
    /// 只连公网地址，网盘给的下载地址都走它
    http: Client,
    /// 不过滤内网地址，只给 WebDAV 用（服务器地址是用户自己填的，常见是局域网 NAS）
    lan_http: Client,
    limiter: RateLimiter,
    /// 基础限速（KB/s，0 不限速）——时段外的值
    base_speed_kb: std::sync::atomic::AtomicU64,
    /// 限速时段配置：Some 时按时段动态切换令牌桶速率
    speed_window: std::sync::Mutex<Option<SpeedWindow>>,
    /// 传输完成/失败时 POST 的 webhook 地址（wpush.cn / Server酱 等）；空 = 关闭
    webhook: std::sync::Mutex<String>,
    file: PathBuf,
    /// 有未保存的改动；进度更新不算，状态变化和续传信息才算
    dirty: AtomicBool,
    inner: Mutex<Inner>,
}

impl TransferManager {
    pub fn new(app: AppHandle, data_dir: &Path) -> Result<Self> {
        // 下载耗时不定，不设总超时；连接和读取分别超时，断流时任务失败而不是一直挂着
        let builder = || {
            Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(60))
                .redirect(crate::drive::redirect_policy())
        };
        // 同 preview：有代理时走代理（不挂公网 DNS 过滤器），无代理保持公网过滤直连；
        // WebDAV 局域网地址始终走不过滤的 lan_http
        let http = if crate::net_proxy::detect().is_some() {
            crate::net_proxy::apply(builder()).build()?
        } else {
            builder().dns_resolver(Arc::new(crate::drive::PublicDnsResolver)).build()?
        };
        let lan_http = builder().build()?;
        let file = data_dir.join("transfers.json");
        let entries = load(&file);
        Ok(Self {
            base_speed_kb: std::sync::atomic::AtomicU64::new(0),
            speed_window: std::sync::Mutex::new(None),
            webhook: std::sync::Mutex::new(String::new()),
            app,
            http,
            lan_http,
            limiter: RateLimiter::default(),
            file,
            dirty: AtomicBool::new(false),
            inner: Mutex::new(Inner { entries, max_concurrent: DEFAULT_CONCURRENT, connections: DEFAULT_CONNECTIONS }),
        })
    }

    /// 设置事件推送地址（传输完成/失败时 POST JSON）；空串关闭。
    /// URL 在设置时校验：只接受 http/https 且指向公网（webhook 地址会被
    /// 本服务主动请求，不能变成内网探测跳板）
    pub fn set_webhook(&self, url: String) {
        let url = url.trim().to_owned();
        let checked = if url.is_empty() {
            String::new()
        } else {
            match crate::drive::public_url(&url) {
                Ok(()) => url,
                Err(e) => {
                    eprintln!("[allpan] webhook 地址被拒绝：{e}");
                    return;
                }
            }
        };
        *self.webhook.lock().expect("webhook lock") = checked;
    }

    /// 任务终态时推 webhook；失败静默（推送是尽力而为的通知通道）
    fn notify_webhook(&self, task: &TransferTask) {
        let url = self.webhook.lock().expect("webhook lock").clone();
        if url.is_empty() || (task.status != Status::Done && task.status != Status::Failed) {
            return;
        }
        let event = if task.status == Status::Done { "transfer_done" } else { "transfer_failed" };
        let payload = serde_json::json!({
            "event": event,
            "name": task.name,
            "driveId": task.drive_id,
            "direction": task.direction,
            "size": task.size,
            "error": task.error,
            "at": chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
        });
        let request = self.http.post(&url).json(&payload);
        tauri::async_runtime::spawn(async move {
            if let Err(e) = request.send().await {
                eprintln!("[allpan] webhook 推送失败：{e}");
            }
        });
    }

    /// 启动后台保存
    pub fn start(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(SAVE_INTERVAL);
            let mut speed_tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if let Err(e) = me.save().await {
                            me.changed();
                            eprintln!("[allpan] 保存传输记录失败：{e}");
                        }
                    }
                    _ = speed_tick.tick() => me.apply_speed(),
                }
            }
        });
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("transfers lock")
    }

    fn changed(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    async fn save(&self) -> Result<()> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let bytes = {
            let inner = self.lock();
            let saved: Vec<_> = inner.entries.iter().map(|e| SavedRef { task: &e.task, spec: &e.spec }).collect();
            serde_json::to_vec(&saved)?
        };
        let tmp = self.file.with_extension("json.tmp");
        fs::write(&tmp, bytes).await?;
        fs::rename(&tmp, &self.file).await?;
        Ok(())
    }

    fn emit(&self, task: &TransferTask) {
        let _ = self.app.emit(EVENT, task);
    }

    pub fn list(&self) -> Vec<TransferTask> {
        self.lock().entries.iter().map(|e| e.task.clone()).collect()
    }

    /// 调小时不会打断正在传输的任务，只影响之后的排队
    pub fn set_max_concurrent(self: &Arc<Self>, n: usize) {
        self.lock().max_concurrent = n.clamp(1, MAX_CONCURRENT);
        self.schedule();
    }

    /// 只影响之后开始的下载；已经分好段的任务续传时沿用原来的分段
    pub fn set_connections(&self, n: usize) {
        self.lock().connections = n.clamp(1, MAX_CONNECTIONS);
    }

    /// 全局下载限速，单位 KB/s，0 表示不限速；正在进行的下载立刻生效
    pub fn set_speed_limit(&self, kb_per_sec: u64) {
        self.base_speed_kb.store(kb_per_sec, Ordering::Relaxed);
        self.apply_speed();
        self.limiter.set(kb_per_sec.saturating_mul(1024));
    }

    /// 限速时段：enabled=false 清除时段，恢复基础限速
    pub fn set_speed_window(&self, enabled: bool, start: String, end: String, kb_per_sec: u64) {
        let window = if enabled {
            parse_hhmm(&start).zip(parse_hhmm(&end)).map(|(s, e)| SpeedWindow {
                start_minute: s,
                end_minute: e,
                kb_per_sec,
            })
        } else {
            None
        };
        *self.speed_window.lock().expect("speed window lock") = window;
        self.apply_speed();
    }

    /// 按当前时间重算令牌桶速率：时段内用时段值，时段外用基础值。
    /// 只在数值变化时调 limiter.set（set 会清空令牌桶，重复调用会造成突发）
    fn apply_speed(&self) {
        let base = self.base_speed_kb.load(Ordering::Relaxed);
        let window = *self.speed_window.lock().expect("speed window lock");
        let now_minute = chrono::Local::now().hour() * 60 + chrono::Local::now().minute();
        let kb = match window {
            Some(w) if in_window(now_minute, w.start_minute, w.end_minute) => w.kb_per_sec,
            _ => base,
        };
        if self.limiter.limit.load(Ordering::Relaxed) != kb.saturating_mul(1024) {
            self.limiter.set(kb.saturating_mul(1024));
        }
    }

    /// 文件夹会递归展开成逐个文件的任务，并在本地建好对应的目录结构；
    /// share 为分享会话时，items 是这个分享里的文件
    pub async fn add_downloads(
        self: &Arc<Self>,
        drive_id: &str,
        items: Vec<DownloadItem>,
        dir: Option<String>,
        share: Option<String>,
    ) -> Result<Vec<TransferTask>> {
        let root = match dir.map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => self
                .app
                .path()
                .download_dir()
                .map_err(|e| AppError::Internal(format!("找不到系统下载目录：{e}")))?,
        };
        // 纵深防御：dir 来自前端字符串。文件名层已有 sanitize，这里挡目录层——
        // 相对路径或含 .. 的路径一律拒绝，被攻破的渲染进程不能把文件写进任意目录
        if !root.is_absolute() || root.components().any(|c| c == std::path::Component::ParentDir) {
            return Err(AppError::Invalid("下载目录必须是绝对路径".into()));
        }
        fs::create_dir_all(&root).await?;
        let drive = self.app.state::<DriveManager>().drive(drive_id).await?;

        // 占用检查必须和入队原子：下面的快照与 enqueue 之间隔着 collect_dir 的
        // 网络等待，并发两次添加同一文件会各自快照、拿到相同 dest，两个任务
        // 并发写同一个 .allpan.part 互相覆盖。用 tokio Mutex（跨 await 安全）
        // 串行化整个「快照→展开→入队」流程；添加下载是用户手动触发的低频
        // 操作，串行没有体验代价。
        static DOWNLOAD_RESERVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _reserve = DOWNLOAD_RESERVE.lock().await;
        // 本批次和队列中未完成的下载占用的路径，避免两个任务写同一个文件
        let mut reserved: HashSet<PathBuf> = self
            .lock()
            .entries
            .iter()
            .filter(|e| e.task.status != Status::Done)
            .filter_map(|e| match &e.spec {
                Spec::Download { dest, .. } => Some(dest.clone()),
                Spec::Upload { .. } | Spec::Cross { .. } => None,
            })
            .collect();
        let mut pending = Vec::new();
        for item in items {
            let dest = unique_path(&root.join(sanitize(&item.name)), item.is_dir, &reserved);
            reserved.insert(dest.clone());
            if item.is_dir {
                collect_dir(drive.as_ref(), item.fid, dest, &mut reserved, &mut pending, share.as_deref()).await?;
            } else {
                pending.push(PendingDownload { fid: item.fid, size: item.size.unwrap_or(0), dest });
            }
        }

        let items = pending
            .into_iter()
            .map(|p| NewTask {
                // 文件夹里的文件显示相对路径，方便区分同名文件
                label: p.dest.strip_prefix(&root).unwrap_or(&p.dest).to_string_lossy().into_owned(),
                size: p.size,
                parent_fid: None,
                source_name: None,
                spec: Spec::Download { fid: p.fid, dest: p.dest, segments: None, share: share.clone() },
            })
            .collect();
        Ok(self.enqueue(drive_id, items))
    }

    /// 本地文件夹会先在网盘上建好（同名的合并），再把其中的文件逐个加入上传
    pub async fn add_uploads(
        self: &Arc<Self>,
        drive_id: &str,
        parent_fid: &str,
        paths: Vec<String>,
    ) -> Result<Vec<TransferTask>> {
        let drive = self.app.state::<DriveManager>().drive(drive_id).await?;
        let mut items = Vec::new();
        for path in paths {
            let src = PathBuf::from(path);
            let meta = fs::metadata(&src).await?;
            if meta.is_dir() {
                collect_local_dir(drive.as_ref(), parent_fid, src, &mut items).await?;
            } else {
                let name = local_name(&src)?;
                items.push(upload_item(src, parent_fid, name.clone(), name, meta.len()));
            }
        }
        Ok(self.enqueue(drive_id, items))
    }

    fn enqueue(self: &Arc<Self>, drive_id: &str, items: Vec<NewTask>) -> Vec<TransferTask> {
        let tasks = {
            let mut inner = self.lock();
            items
                .into_iter()
                .map(|item| {
                    let direction = match item.spec {
                        Spec::Download { .. } => Direction::Download,
                        Spec::Upload { .. } => Direction::Upload,
                        Spec::Cross { .. } => Direction::Cross,
                    };
                    let task = TransferTask {
                        id: Uuid::new_v4().to_string(),
                        name: item.label,
                        direction,
                        drive_id: drive_id.to_owned(),
                        size: item.size,
                        transferred: 0,
                        speed: 0,
                        status: Status::Waiting,
                        path: item.spec.local_path().to_string_lossy().into_owned(),
                        parent_fid: item.parent_fid,
                        source_name: item.source_name,
                        hashing: false,
                        error: None,
                        finished_at: None,
                    };
                    inner.entries.push(Entry { task: task.clone(), spec: item.spec, cancel: None });
                    task
                })
                .collect()
        };
        self.changed();
        self.schedule();
        tasks
    }

    /// 进行中或等待中 → 暂停；已暂停或失败 → 重新排队
    pub fn toggle(self: &Arc<Self>, id: &str) -> Result<()> {
        let (task, resumed) = {
            let mut inner = self.lock();
            let entry = inner.get_mut(id)?;
            let resumed = match entry.task.status {
                Status::Running | Status::Waiting => !pause_entry(entry),
                Status::Paused | Status::Failed => resume_entry(entry),
                Status::Done => return Ok(()),
            };
            (entry.task.clone(), resumed)
        };
        self.changed();
        self.emit(&task);
        if resumed {
            self.schedule();
        }
        Ok(())
    }

    pub fn pause_all(&self) {
        let tasks: Vec<_> =
            self.lock().entries.iter_mut().filter_map(|e| pause_entry(e).then(|| e.task.clone())).collect();
        self.changed();
        for task in &tasks {
            self.emit(task);
        }
    }

    pub fn resume_all(self: &Arc<Self>) {
        let tasks: Vec<_> =
            self.lock().entries.iter_mut().filter_map(|e| resume_entry(e).then(|| e.task.clone())).collect();
        self.changed();
        for task in &tasks {
            self.emit(task);
        }
        self.schedule();
    }

    /// 未完成的下载会连同 .part 一起删掉；已完成的只从列表移除，文件保留
    pub async fn remove(&self, id: &str) -> Result<()> {
        let entry = {
            let mut inner = self.lock();
            let index = inner
                .entries
                .iter()
                .position(|e| e.task.id == id)
                .ok_or_else(|| AppError::Invalid("找不到该传输任务".into()))?;
            inner.entries.remove(index)
        };
        self.changed();
        match (&entry.cancel, &entry.spec) {
            // 传输停下来时发现任务已被移除，会自己清理 .part
            (Some(token), _) => token.cancel(),
            (None, Spec::Download { dest, .. }) if entry.task.status != Status::Done => {
                let _ = fs::remove_file(part_path(dest)).await;
            }
            // 跨盘任务没有落地的本地文件，暂存文件直接删（下载段没完成时完整文件不存在，
            // 只删 .part；完成了就是整个暂存文件）
            (None, Spec::Cross { staging, .. }) if entry.task.status != Status::Done => {
                let _ = fs::remove_file(staging).await;
                let _ = fs::remove_file(part_path(staging)).await;
            }
            _ => {}
        }
        Ok(())
    }

    /// 已完成下载的本地文件路径；只认传输列表里的任务，前端不能借此打开任意路径
    pub fn done_path(&self, id: &str) -> Result<PathBuf> {
        let inner = self.lock();
        let entry = inner
            .entries
            .iter()
            .find(|e| e.task.id == id)
            .ok_or_else(|| AppError::Invalid("找不到该传输任务".into()))?;
        match &entry.spec {
            Spec::Download { dest, .. } if entry.task.status == Status::Done => Ok(dest.clone()),
            _ => Err(AppError::Invalid("只有下载完成的文件才能打开".into())),
        }
    }

    pub fn clear_done(&self) {
        self.lock().entries.retain(|e| e.task.status != Status::Done);
        self.changed();
    }

    fn schedule(self: &Arc<Self>) {
        let jobs: Vec<(TransferTask, Job)> = {
            let mut inner = self.lock();
            let max = inner.max_concurrent;
            let mut running = inner.entries.iter().filter(|e| e.cancel.is_some()).count();
            let mut jobs = Vec::new();
            for entry in &mut inner.entries {
                if running >= max {
                    break;
                }
                if entry.task.status != Status::Waiting || entry.cancel.is_some() {
                    continue;
                }
                let token = CancellationToken::new();
                entry.cancel = Some(token.clone());
                entry.task.status = Status::Running;
                entry.task.speed = 0;
                entry.task.error = None;
                running += 1;
                let job = Job {
                    id: entry.task.id.clone(),
                    drive_id: entry.task.drive_id.clone(),
                    spec: entry.spec.clone(),
                    token,
                };
                jobs.push((entry.task.clone(), job));
            }
            jobs
        };
        if !jobs.is_empty() {
            self.changed();
        }
        for (task, job) in jobs {
            self.emit(&task);
            tauri::async_runtime::spawn(Arc::clone(self).run(job));
        }
    }

    async fn run(self: Arc<Self>, job: Job) {
        let result = match &job.spec {
            Spec::Download { fid, dest, segments, share } => {
                self.download(&job, fid, dest, segments.clone(), share.as_deref()).await.map(Some)
            }
            Spec::Upload { src, parent_fid, name, resume } => {
                self.upload(&job, src, parent_fid, name, resume.clone()).await.map(|()| None)
            }
            Spec::Cross { segments, resume, .. } => {
                self.cross(&job, segments.clone(), resume.clone()).await.map(|()| None)
            }
        };
        // 下载成功时 .part 已经改名成正式文件；如果任务恰好在这之后、拿锁之前被移除，
        // 下面清理时要删的是这个文件，而不是已经不存在的 .part
        let saved_path = result.as_ref().ok().and_then(Clone::clone);
        let mut cleanup_staging = None;
        let finished = {
            let mut inner = self.lock();
            inner.entries.iter_mut().find(|e| e.task.id == job.id).map(|entry| {
                entry.cancel = None;
                entry.task.speed = 0;
                entry.task.hashing = false;
                match result {
                    Ok(saved) => {
                        entry.task.status = Status::Done;
                        entry.task.transferred = entry.task.size;
                        entry.task.finished_at = Some(chrono::Local::now().format("%Y-%m-%d %H:%M").to_string());
                        match (&mut entry.spec, saved) {
                            (Spec::Download { dest, segments, .. }, Some(path)) => {
                                entry.task.path = path.to_string_lossy().into_owned();
                                *dest = path;
                                *segments = None;
                            }
                            (Spec::Upload { resume, .. }, _) => *resume = None,
                            // 跨盘完成：上传段的续传信息作废，暂存文件在锁外删（不能跨 await 持锁）
                            (Spec::Cross { resume, staging, .. }, _) => {
                                *resume = None;
                                cleanup_staging = Some(staging.clone());
                            }
                            _ => {}
                        }
                    }
                    // 暂停：状态已在 pause 时改好；暂停后又点了继续则保持 Waiting，下面重新调度
                    Err(_) if job.token.is_cancelled() => {}
                    Err(e) => {
                        entry.task.status = Status::Failed;
                        entry.task.error = Some(e.to_string());
                    }
                }
                entry.task.clone()
            })
        };
        self.changed();
        if let Some(staging) = cleanup_staging {
            let _ = fs::remove_file(&staging).await;
            let _ = fs::remove_file(part_path(&staging)).await;
        }
        match finished {
            Some(task) => {
                if task.status == Status::Failed {
                    eprintln!("[allpan] 传输失败 {}：{}", task.name, task.error.as_deref().unwrap_or(""));
                }
                self.emit(&task);
                self.notify_webhook(&task);
            }
            // 任务在传输中被移除：用户要的是不保留这次下载，连同刚完成的文件一起删
            None => {
                match &job.spec {
                    Spec::Download { dest, .. } => {
                        let _ = fs::remove_file(part_path(dest)).await;
                    }
                    Spec::Cross { staging, .. } => {
                        let _ = fs::remove_file(staging).await;
                        let _ = fs::remove_file(part_path(staging)).await;
                    }
                    _ => {}
                }
                if let Some(path) = &saved_path {
                    let _ = fs::remove_file(path).await;
                }
            }
        }
        self.schedule();
    }

    /// 只在任务仍在传输时更新并推送
    fn update(&self, id: &str, f: impl FnOnce(&mut TransferTask)) {
        let task = {
            let mut inner = self.lock();
            match inner.entries.iter_mut().find(|e| e.task.id == id) {
                Some(entry) if entry.task.status == Status::Running => {
                    f(&mut entry.task);
                    entry.task.clone()
                }
                _ => return,
            }
        };
        self.emit(&task);
    }

    async fn upload(
        self: &Arc<Self>,
        job: &Job,
        src: &Path,
        parent_fid: &str,
        name: &str,
        resume: Option<Value>,
    ) -> Result<()> {
        let drive = self.app.state::<DriveManager>().drive(&job.drive_id).await?;
        let size = fs::metadata(src).await?.len();
        self.update(&job.id, |t| {
            t.size = size;
            t.transferred = 0;
        });
        let ctx = UploadCtx {
            resume,
            progress: self.upload_progress(&job.id),
            checkpoint: self.upload_checkpoint(&job.id),
            cancel: job.token.clone(),
        };
        tokio::select! {
            result = drive.upload(parent_fid, name, src, ctx) => result,
            () = job.token.cancelled() => Err(AppError::Cancelled),
        }
    }

    fn upload_progress(self: &Arc<Self>, id: &str) -> Arc<dyn Fn(UploadProgress) + Send + Sync> {
        let me = Arc::clone(self);
        let id = id.to_owned();
        // 上次上报的时间和字节数，用于估算速度；校验阶段不计时
        let mark: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
        Arc::new(move |progress| match progress {
            UploadProgress::Hashing(n) => {
                *mark.lock().expect("mark lock") = None;
                me.update(&id, |t| {
                    t.hashing = true;
                    t.transferred = n;
                    t.speed = 0;
                });
            }
            UploadProgress::Uploading(n) => {
                // 按流帧上报的驱动（光鸭 BytesCodec 8KB/帧）不加节流时，20MB/s
                // 上传会每秒 emit 两千多次全量任务 JSON 到前端。与下载路径同款
                // 500ms 节流；完成态由 finish 路径置 transferred=size 保证准确
                let now = Instant::now();
                let (due, speed) = {
                    let mut mark = mark.lock().expect("mark lock");
                    let (due, speed) = match *mark {
                        Some((at, prev)) if n > prev => {
                            let elapsed = now.duration_since(at);
                            let speed = ((n - prev) as f64 / elapsed.as_secs_f64().max(0.001)) as u64;
                            (elapsed >= PROGRESS_INTERVAL, speed)
                        }
                        _ => (true, 0),
                    };
                    if due {
                        *mark = Some((now, n));
                    }
                    (due, speed)
                };
                if due {
                    me.update(&id, |t| {
                        t.hashing = false;
                        t.transferred = n;
                        t.speed = speed;
                    });
                }
            }
        })
    }

    fn upload_checkpoint(self: &Arc<Self>, id: &str) -> Arc<dyn Fn(Option<Value>) + Send + Sync> {
        let me = Arc::clone(self);
        let id = id.to_owned();
        Arc::new(move |state| {
            if let Some(entry) = me.lock().entries.iter_mut().find(|e| e.task.id == id) {
                match &mut entry.spec {
                    Spec::Upload { resume, .. } => *resume = state,
                    Spec::Cross { resume, .. } => *resume = state,
                    _ => {}
                }
            }
            me.changed();
        })
    }

    /// 跨盘转存任务主体：下载段（源盘 → 本地暂存）→ 上传段（暂存 → 目标盘）。
    /// 两段分别复用 download/upload 的分段、限速、进度和续传机制：
    /// 下载段的 dest 就是暂存文件；上传段沿用 resume/checkpoint。
    /// 暂存文件完整存在时跳过下载段——上次上传段中断的重试直接从上传开始。
    async fn cross(self: &Arc<Self>, job: &Job, saved: Option<Vec<Segment>>, resume: Option<Value>) -> Result<()> {
        let Spec::Cross { source_drive, source_fid, target_drive, target_parent_fid, name, staging, .. } = &job.spec
        else {
            return Err(AppError::Internal("任务类型不是跨盘转存".into()));
        };
        // 暂存文件的长度对得上任务大小 ⇒ 下载段之前已完成（.part 成功改名才会有暂存文件）
        let staged_len = fs::metadata(staging).await.ok().map(|m| m.len());
        let complete = match staged_len {
            Some(len) if len > 0 => Some(len) == self.known_size(&job.id),
            // 0 字节文件下载完就是 0 长度的暂存文件
            Some(_) => self.known_size(&job.id) == Some(0),
            None => false,
        };
        if staged_len.is_some() && !complete {
            let _ = fs::remove_file(staging).await;
            let _ = fs::remove_file(part_path(staging)).await;
        }
        if !complete {
            let src_job =
                Job { id: job.id.clone(), drive_id: source_drive.clone(), spec: job.spec.clone(), token: job.token.clone() };
            self.download(&src_job, source_fid, staging, saved, None).await?;
        }
        // 支持秒传的网盘（夸克/123/光鸭等对本地文件算哈希后直传）会自动命中秒传，
        // 上传段零流量；不支持的就老实传
        let dst_job =
            Job { id: job.id.clone(), drive_id: target_drive.clone(), spec: job.spec.clone(), token: job.token.clone() };
        self.upload(&dst_job, staging, target_parent_fid, name, resume).await
    }

    /// 跨盘转存：把 A 盘的文件/文件夹复制到 B 盘指定目录。文件夹结构先在目标盘建好
    /// （ensure_folder 同名合并），文件逐个入队走「下载到本地暂存 → 上传」中继。
    /// 任务挂在目标盘名下，完成后前端刷新目标目录
    pub async fn add_cross_transfers(
        self: &Arc<Self>,
        source_drive_id: &str,
        target_drive_id: &str,
        target_parent_fid: &str,
        items: Vec<DownloadItem>,
    ) -> Result<Vec<TransferTask>> {
        let manager = self.app.state::<DriveManager>();
        let source = manager.drive(source_drive_id).await?;
        let target = manager.drive(target_drive_id).await?;
        let source_name = manager.list().into_iter().find(|a| a.id == source_drive_id).map(|a| a.name);

        let staging_root = self.file.parent().expect("transfers.json 必有父目录").join("cross-staging");
        fs::create_dir_all(&staging_root).await?;
        let ctx = CrossContext {
            source: source.as_ref(),
            target: target.as_ref(),
            source_drive_id,
            target_drive_id,
            source_name: source_name.as_deref(),
            staging_root: &staging_root,
        };

        let mut tasks = Vec::new();
        for item in items {
            if item.is_dir {
                let target_fid = target.ensure_folder(target_parent_fid, &sanitize(&item.name)).await?;
                collect_cross(&ctx, item.fid, item.name, target_fid, &mut tasks).await?;
            } else {
                tasks.push(cross_task(&ctx, target_parent_fid, &item.name, &item.name, item.fid, item.size.unwrap_or(0)));
            }
        }
        Ok(self.enqueue(target_drive_id, tasks))
    }

    /// 返回最终保存的路径（目标被占用时会自动改名）；share 为分享会话时下载的是别人分享的文件
    async fn download(
        &self,
        job: &Job,
        fid: &str,
        dest: &Path,
        saved: Option<Vec<Segment>>,
        share: Option<&str>,
    ) -> Result<PathBuf> {
        let drive = self.app.state::<DriveManager>().drive(&job.drive_id).await?;
        let fetch = async {
            match share {
                Some(session) => drive.share_download_link(session, fid).await.map(|d| (d.link, d.cleanup)),
                None => drive.download_link(fid).await.map(|link| (link, None)),
            }
        };
        let (mut link, cleanup) = tokio::select! {
            got = fetch => got?,
            () = job.token.cancelled() => return Err(AppError::Cancelled),
        };
        // 分享的下载地址可能不带大小，用列表里的大小，分段下载和完整性检查都要用到
        if link.size.is_none() {
            link.size = self.known_size(&job.id);
        }
        let result = self.save_to(job, &link, dest, saved, drive.max_connections()).await;
        // 为了拿下载地址转存到自己网盘的临时副本，下完（或失败、暂停）就删掉
        if let Some(temp) = cleanup
            && let Err(e) = drive.delete_temp(&[temp]).await
        {
            eprintln!("[allpan] 删除临时文件失败：{e}");
        }
        result
    }

    fn known_size(&self, id: &str) -> Option<u64> {
        self.lock().entries.iter().find(|e| e.task.id == id).map(|e| e.task.size).filter(|&s| s > 0)
    }

    async fn save_to(
        &self,
        job: &Job,
        link: &DownloadLink,
        dest: &Path,
        saved: Option<Vec<Segment>>,
        max_connections: usize,
    ) -> Result<PathBuf> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).await?;
        }
        let part = part_path(dest);
        if let Some(size) = link.size {
            self.update(&job.id, |t| t.size = size);
        }
        let connections = self.lock().connections.min(max_connections).max(1);
        let pieces = link.size.map_or(1, |size| segment_count(size, connections));
        match link.size {
            // 之前分段下载过的继续分段，.part 里的进度才能用上
            Some(size)
                if (pieces >= 2 || saved.is_some()) && self.supports_range(job, link).await? =>
            {
                self.download_segmented(job, link, &part, size, saved, pieces).await?;
            }
            // 之前是分段下载的话，.part 是预分配的整个文件，长度不代表进度，只能从头下
            _ => self.download_single(job, link, &part, saved.is_some()).await?,
        }

        // Windows 上 rename 会覆盖已有文件，下载期间目标被占用时换个名字
        let dest = if fs::try_exists(dest).await.unwrap_or(false) {
            unique_path(dest, false, &HashSet::new())
        } else {
            dest.to_owned()
        };
        fs::rename(&part, &dest).await?;
        Ok(dest)
    }

    fn request(&self, job: &Job, link: &DownloadLink) -> reqwest::RequestBuilder {
        let http = if job.drive_id.starts_with("webdav-") { &self.lan_http } else { &self.http };
        let mut request = http.get(&link.url);
        for (name, value) in &link.headers {
            request = request.header(*name, value);
        }
        request
    }

    async fn supports_range(&self, job: &Job, link: &DownloadLink) -> Result<bool> {
        let request = self.request(job, link).header(header::RANGE, "bytes=0-0");
        let response = tokio::select! {
            response = request.send() => response?,
            () = job.token.cancelled() => return Err(AppError::Cancelled),
        };
        Ok(response.status() == StatusCode::PARTIAL_CONTENT)
    }

    /// 单连接下载，进度就是 .part 的长度；discard 为真时丢弃已有的 .part
    async fn download_single(&self, job: &Job, link: &DownloadLink, part: &Path, discard: bool) -> Result<()> {
        let mut offset = if discard { 0 } else { fs::metadata(part).await.map(|m| m.len()).unwrap_or(0) };
        if link.size.is_some_and(|size| offset > size) {
            offset = 0;
        }
        self.update(&job.id, |t| t.transferred = offset);
        if link.size == Some(0) {
            fs::write(part, b"").await?;
            return Ok(());
        }
        if !discard && link.size == Some(offset) {
            return Ok(());
        }

        let mut request = self.request(job, link);
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let response = tokio::select! {
            response = request.send() => response?,
            () = job.token.cancelled() => return Err(AppError::Cancelled),
        };
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(AppError::Api(format!("下载请求失败（{}）", describe_failure(status, &body))));
        }
        // 服务器忽略 Range 时只能从头下载
        let resumed = offset > 0 && status == StatusCode::PARTIAL_CONTENT;
        if resumed {
            // 206 的起点必须正好接在 .part 末尾，否则拼出来的文件是错的
            let range_start = content_range(&response).map(|(start, _)| start);
            if range_start.is_some_and(|start| start != offset) {
                return Err(AppError::Api("服务器返回的续传位置不对，请删除任务后重新下载".into()));
            }
        } else {
            offset = 0;
        }
        // 网盘没给大小时，用响应头里的总长度兜底，连接中途断开才能发现文件不完整
        let expected = link.size.or_else(|| {
            if resumed {
                content_range(&response).and_then(|(_, total)| total)
            } else {
                response.content_length()
            }
        });
        let mut file = if resumed {
            fs::OpenOptions::new().append(true).open(part).await?
        } else {
            fs::File::create(part).await?
        };

        let mut done = offset;
        let (mut mark_at, mut mark_done) = (Instant::now(), done);
        let mut stream = response.bytes_stream();
        loop {
            let next = tokio::select! {
                next = stream.next() => next,
                () = job.token.cancelled() => {
                    file.flush().await?;
                    return Err(AppError::Cancelled);
                }
            };
            let Some(chunk) = next else { break };
            let chunk = chunk?;
            self.limiter.acquire(chunk.len(), &job.token).await;
            file.write_all(&chunk).await?;
            done += chunk.len() as u64;
            let elapsed = mark_at.elapsed();
            if elapsed >= PROGRESS_INTERVAL {
                let speed = ((done - mark_done) as f64 / elapsed.as_secs_f64()) as u64;
                self.update(&job.id, |t| {
                    t.transferred = done;
                    t.speed = speed;
                });
                (mark_at, mark_done) = (Instant::now(), done);
            }
        }
        file.flush().await?;
        drop(file);

        if let Some(size) = expected
            && done != size
        {
            // 少了可以续传；多了说明 .part 已经不可信，删掉下次从头下
            if done > size {
                let _ = fs::remove_file(part).await;
            }
            return Err(AppError::Api(format!("下载不完整（{done} / {size} 字节），可重试继续")));
        }
        Ok(())
    }

    /// 多连接分段下载：.part 预分配到完整大小，每段用自己的 Range 请求写到对应位置。
    /// 各段进度随队列保存，暂停、失败或重启后从每段已写到的位置接着下。
    async fn download_segmented(
        &self,
        job: &Job,
        link: &DownloadLink,
        part: &Path,
        size: u64,
        saved: Option<Vec<Segment>>,
        pieces: usize,
    ) -> Result<()> {
        let part_len = fs::metadata(part).await.map(|m| m.len()).ok();
        let segments = match saved {
            Some(segments) if part_len == Some(size) && segments_valid(&segments, size) => segments,
            _ => {
                let file = fs::File::create(part).await?;
                file.set_len(size).await?;
                split_segments(size, pieces)
            }
        };
        let count = segments.len();
        let state = Mutex::new(SegmentState { mark_at: Instant::now(), mark_done: 0, segments });
        let done = {
            let mut s = state.lock().expect("segments lock");
            s.mark_done = s.total();
            s.mark_done
        };
        self.update(&job.id, |t| t.transferred = done);

        let result = try_join_all((0..count).map(|i| self.fetch_segment(job, link, part, i, &state))).await;
        // 不论成功与否都记下各段进度，下次从这里继续（每段退出前都已 sync 到磁盘）
        let segments = state.into_inner().expect("segments lock").segments;
        let complete = segments.iter().all(|s| s.start + s.done >= s.end);
        self.save_segments(&job.id, segments);
        result?;
        // 每段都必须写满，才能把 .part 当成完整文件改名
        if !complete {
            return Err(AppError::Api(format!("{INTERRUPTED}，可重试继续")));
        }
        Ok(())
    }

    /// 单段失败时从这段已写到的位置重试，避免一个连接出错就让整个文件失败
    async fn fetch_segment(
        &self,
        job: &Job,
        link: &DownloadLink,
        part: &Path,
        index: usize,
        state: &Mutex<SegmentState>,
    ) -> Result<()> {
        let mut attempt = 0;
        loop {
            match self.fetch_segment_once(job, link, part, index, state).await {
                Err(e) if attempt < SEGMENT_RETRIES && retryable(&e) && !job.token.is_cancelled() => {
                    attempt += 1;
                    eprintln!("[allpan] 第 {} 段下载出错，{attempt} 秒后重试：{e}", index + 1);
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(u64::from(attempt))) => {}
                        () = job.token.cancelled() => return Err(AppError::Cancelled),
                    }
                }
                other => return other,
            }
        }
    }

    async fn fetch_segment_once(
        &self,
        job: &Job,
        link: &DownloadLink,
        part: &Path,
        index: usize,
        state: &Mutex<SegmentState>,
    ) -> Result<()> {
        let (start, end) = {
            let s = state.lock().expect("segments lock");
            let seg = s.segments[index];
            (seg.start + seg.done, seg.end)
        };
        if start >= end {
            return Ok(());
        }
        let request = self.request(job, link).header(header::RANGE, format!("bytes={start}-{}", end - 1));
        let response = tokio::select! {
            response = request.send() => response?,
            () = job.token.cancelled() => return Err(AppError::Cancelled),
        };
        let status = response.status();
        if status != StatusCode::PARTIAL_CONTENT {
            // 返回 200 说明服务器忽略了 Range，响应体是整个文件，不能读进来
            let body = if status.is_success() { String::new() } else { response.text().await.unwrap_or_default() };
            return Err(AppError::Api(format!("分段下载请求失败（{}）", describe_failure(status, &body))));
        }
        let mut file = fs::OpenOptions::new().write(true).open(part).await?;
        file.seek(SeekFrom::Start(start)).await?;
        let mut pos = start;
        let mut stream = response.bytes_stream();
        while pos < end {
            let next = tokio::select! {
                next = stream.next() => next,
                () = job.token.cancelled() => {
                    file.flush().await?;
                    file.sync_data().await?;
                    return Err(AppError::Cancelled);
                }
            };
            let chunk = match next {
                None => break,
                Some(Ok(chunk)) => chunk,
                Some(Err(e)) => {
                    // 断流前已写的部分落盘，重试和续传才能接着用
                    file.flush().await?;
                    file.sync_data().await?;
                    return Err(e.into());
                }
            };
            // 服务器多给的部分不写，避免覆盖下一段
            let take = chunk.len().min((end - pos) as usize);
            self.limiter.acquire(take, &job.token).await;
            file.write_all(&chunk[..take]).await?;
            pos += take as u64;
            if let Some((total, speed, segments)) = advance(state, index, take as u64) {
                self.update(&job.id, |t| {
                    t.transferred = total;
                    t.speed = speed;
                });
                // 进度存进队列之前先把数据刷到磁盘，否则断电后进度会比文件里实际有的多，
                // 续传时跳过的那段就成了全零
                file.flush().await?;
                file.sync_data().await?;
                self.save_segments(&job.id, segments);
            }
        }
        file.flush().await?;
        file.sync_data().await?;
        if pos < end {
            return Err(AppError::Api(format!("{INTERRUPTED}，可重试继续")));
        }
        Ok(())
    }

    fn save_segments(&self, id: &str, saved: Vec<Segment>) {
        if let Some(entry) = self.lock().entries.iter_mut().find(|e| e.task.id == id) {
            match &mut entry.spec {
                Spec::Download { segments, .. } => *segments = Some(saved),
                Spec::Cross { segments, .. } => *segments = Some(saved),
                _ => {}
            }
        }
        self.changed();
    }
}

/// 解析 206 响应的 `Content-Range: bytes 100-199/1000`，返回 (起点, 总长度)；总长度是 `*` 时为 None
fn content_range(response: &reqwest::Response) -> Option<(u64, Option<u64>)> {
    let value = response.headers().get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = value.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse().ok()?;
    Some((start, total.trim().parse().ok()))
}

/// 记录一段新写入的字节；到了上报间隔时返回 (总进度, 速度, 各段进度)
fn advance(state: &Mutex<SegmentState>, index: usize, bytes: u64) -> Option<(u64, u64, Vec<Segment>)> {
    let mut s = state.lock().expect("segments lock");
    s.segments[index].done += bytes;
    let elapsed = s.mark_at.elapsed();
    if elapsed < PROGRESS_INTERVAL {
        return None;
    }
    let total = s.total();
    let speed = (total.saturating_sub(s.mark_done) as f64 / elapsed.as_secs_f64()) as u64;
    s.mark_at = Instant::now();
    s.mark_done = total;
    Some((total, speed, s.segments.clone()))
}

/// 按连接数分段，但每段不小于 SEGMENT_MIN_LEN
fn segment_count(size: u64, connections: usize) -> usize {
    let by_size = (size / SEGMENT_MIN_LEN).max(1);
    (connections.max(1) as u64).min(by_size) as usize
}

fn split_segments(size: u64, pieces: usize) -> Vec<Segment> {
    let pieces = pieces.max(1) as u64;
    let len = size.div_ceil(pieces).max(1);
    (0..pieces)
        .map(|i| Segment { start: i * len, end: ((i + 1) * len).min(size), done: 0 })
        .filter(|s| s.start < s.end)
        .collect()
}

/// 网络错误、连接中断、服务端 5xx 和 429 值得重试；4xx 之类重试也没用
fn retryable(e: &AppError) -> bool {
    match e {
        AppError::Network(_) => true,
        AppError::Api(m) => m.starts_with(INTERRUPTED) || m.contains("（HTTP 5") || m.contains("HTTP 429"),
        _ => false,
    }
}

/// 保存的分段必须从 0 开始首尾相接地覆盖整个文件
fn segments_valid(segments: &[Segment], size: u64) -> bool {
    let mut expected = 0;
    for s in segments {
        if s.start != expected || s.end <= s.start || s.done > s.len() {
            return false;
        }
        expected = s.end;
    }
    !segments.is_empty() && expected == size
}

/// 读取上次保存的队列；进行中的任务恢复为暂停，由用户决定何时继续
fn load(path: &Path) -> Vec<Entry> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let saved: Vec<Saved> = match serde_json::from_slice(&bytes) {
        Ok(saved) => saved,
        Err(e) => {
            eprintln!("[allpan] 传输记录无法读取，已忽略：{e}");
            return Vec::new();
        }
    };
    saved
        .into_iter()
        .map(|Saved { mut task, spec }| {
            if matches!(task.status, Status::Running | Status::Waiting) {
                task.status = Status::Paused;
            }
            if task.hashing {
                task.transferred = 0;
                task.hashing = false;
            }
            task.speed = 0;
            Entry { task, spec, cancel: None }
        })
        .collect()
}

fn pause_entry(entry: &mut Entry) -> bool {
    if !matches!(entry.task.status, Status::Running | Status::Waiting) {
        return false;
    }
    entry.task.status = Status::Paused;
    entry.task.speed = 0;
    if let Some(token) = &entry.cancel {
        token.cancel();
    }
    true
}

/// 重新排队；如果上一次传输还没完全停下，会等它结束后再调度
fn resume_entry(entry: &mut Entry) -> bool {
    if !matches!(entry.task.status, Status::Paused | Status::Failed) {
        return false;
    }
    entry.task.status = Status::Waiting;
    entry.task.error = None;
    true
}

async fn collect_dir(
    drive: &dyn Drive,
    fid: String,
    dir: PathBuf,
    reserved: &mut HashSet<PathBuf>,
    out: &mut Vec<PendingDownload>,
    share: Option<&str>,
) -> Result<()> {
    let mut stack = vec![(fid, dir)];
    while let Some((fid, dir)) = stack.pop() {
        // 空文件夹也在本地建出来
        fs::create_dir_all(&dir).await?;
        let children = match share {
            Some(session) => drive.list_share(session, &fid).await?,
            None => drive.list(&fid).await?,
        };
        for child in children {
            let path = unique_path(&dir.join(sanitize(&child.name)), child.is_dir, reserved);
            reserved.insert(path.clone());
            if child.is_dir {
                stack.push((child.fid, path));
            } else {
                out.push(PendingDownload { fid: child.fid, size: child.size.unwrap_or(0), dest: path });
            }
        }
    }
    Ok(())
}

/// 跨盘展开/入队共用的环境；两段驱动实例与源盘名整批共享
struct CrossContext<'a> {
    source: &'a dyn Drive,
    target: &'a dyn Drive,
    source_drive_id: &'a str,
    target_drive_id: &'a str,
    source_name: Option<&'a str>,
    staging_root: &'a Path,
}

/// 递归展开源盘文件夹：目标盘按同结构建目录（ensure_folder 同名合并），文件生成跨盘任务。
/// 显式栈代替递归，防超深目录爆栈（与 collect_dir 同款）
async fn collect_cross(
    ctx: &CrossContext<'_>,
    src_fid: String,
    rel: String,
    target_fid: String,
    out: &mut Vec<NewTask>,
) -> Result<()> {
    let mut stack = vec![(src_fid, rel, target_fid)];
    while let Some((src_fid, rel, target_fid)) = stack.pop() {
        let children = ctx.source.list(&src_fid).await?;
        for child in children {
            let child_rel = format!("{rel}/{}", child.name);
            if child.is_dir {
                let sub = ctx.target.ensure_folder(&target_fid, &sanitize(&child.name)).await?;
                stack.push((child.fid, child_rel, sub));
            } else {
                let name = child.name.clone();
                out.push(cross_task(ctx, &target_fid, &child_rel, &name, child.fid, child.size.unwrap_or(0)));
            }
        }
    }
    Ok(())
}

/// 单个跨盘任务；label 用相对路径区分同名文件，name 只取末段（目标盘里的文件名）
fn cross_task(ctx: &CrossContext<'_>, target_parent_fid: &str, label: &str, name: &str, fid: String, size: u64) -> NewTask {
    NewTask {
        label: label.to_owned(),
        size,
        parent_fid: Some(target_parent_fid.to_owned()),
        source_name: ctx.source_name.map(str::to_owned),
        spec: Spec::Cross {
            source_drive: ctx.source_drive_id.to_owned(),
            source_fid: fid,
            target_drive: ctx.target_drive_id.to_owned(),
            target_parent_fid: target_parent_fid.to_owned(),
            name: name.to_owned(),
            staging: ctx
                .staging_root
                .join(format!("{}-{}", &Uuid::new_v4().simple().to_string()[..8], sanitize(name))),
            segments: None,
            resume: None,
        },
    }
}

async fn collect_local_dir(drive: &dyn Drive, parent_fid: &str, dir: PathBuf, out: &mut Vec<NewTask>) -> Result<()> {
    let label = local_name(&dir)?;
    let mut stack = vec![(dir, parent_fid.to_owned(), label)];
    while let Some((dir, parent, label)) = stack.pop() {
        let fid = drive.ensure_folder(&parent, &local_name(&dir)?).await?;
        let mut entries = fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            // file_type 不跟随符号链接，链接直接跳过，避免循环
            let kind = entry.file_type().await?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_label = format!("{label}/{name}");
            if kind.is_dir() {
                stack.push((entry.path(), fid.clone(), child_label));
            } else if kind.is_file() {
                let size = entry.metadata().await?.len();
                out.push(upload_item(entry.path(), &fid, name, child_label, size));
            }
        }
    }
    Ok(())
}

fn upload_item(src: PathBuf, parent_fid: &str, name: String, label: String, size: u64) -> NewTask {
    NewTask {
        label,
        size,
        parent_fid: Some(parent_fid.to_owned()),
        source_name: None,
        spec: Spec::Upload { src, parent_fid: parent_fid.to_owned(), name, resume: None },
    }
}

fn local_name(path: &Path) -> Result<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| AppError::Invalid(format!("不能上传整个磁盘：{}", path.display())))
}

fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

/// 被占用时追加 " (1)"、" (2)"……，文件保留扩展名
fn unique_path(path: &Path, is_dir: bool, reserved: &HashSet<PathBuf>) -> PathBuf {
    let taken = |p: &Path| reserved.contains(p) || p.exists() || (!is_dir && part_path(p).exists());
    if !taken(path) {
        return path.to_owned();
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && !is_dir => name.split_at(i),
        _ => (name.as_str(), ""),
    };
    (1..)
        .map(|i| path.with_file_name(format!("{stem} ({i}){ext}")))
        .find(|p| !taken(p))
        .expect("无限序列总能找到可用的名字")
}

/// 网盘允许而 Windows 不允许的文件名字符换成 "_"，同时挡住 ".." 之类的路径穿越
fn sanitize(name: &str) -> String {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_start().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return "_".to_owned();
    }
    let stem = trimmed.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_blocks_invalid_and_traversal_names() {
        assert_eq!(sanitize("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize(".."), "_");
        assert_eq!(sanitize("../etc"), ".._etc");
        assert_eq!(sanitize("报告. "), "报告");
        assert_eq!(sanitize("con.txt"), "_con.txt");
    }

    #[test]
    fn unique_path_keeps_extension() {
        let reserved = HashSet::from([PathBuf::from("x/a.txt"), PathBuf::from("x/a (1).txt")]);
        assert_eq!(unique_path(Path::new("x/a.txt"), false, &reserved), PathBuf::from("x/a (2).txt"));
        let reserved = HashSet::from([PathBuf::from("x/v1.0")]);
        assert_eq!(unique_path(Path::new("x/v1.0"), true, &reserved), PathBuf::from("x/v1.0 (1)"));
    }

    #[test]
    fn segments_cover_file() {
        let size = 100 * 1024 * 1024 + 3;
        let segments = split_segments(size, 4);
        assert_eq!(segments.len(), 4);
        assert!(segments_valid(&segments, size));
        assert_eq!(segments.iter().map(Segment::len).sum::<u64>(), size);
        // 少一段、大小对不上、进度超出段长都视为无效
        assert!(!segments_valid(&segments[1..], size));
        assert!(!segments_valid(&segments, size + 1));
        let mut broken = segments.clone();
        broken[0].done = broken[0].len() + 1;
        assert!(!segments_valid(&broken, size));
        assert!(split_segments(2, 4).iter().all(|s| s.start < s.end));
        assert_eq!(split_segments(10, 1), vec![Segment { start: 0, end: 10, done: 0 }]);
    }

    #[test]
    fn connection_count() {
        let mb = 1024 * 1024;
        assert_eq!(segment_count(5 * mb, 32), 1);
        assert_eq!(segment_count(20 * mb, 32), 2);
        assert_eq!(segment_count(1024 * mb, 32), 32);
        assert_eq!(segment_count(1024 * mb, 8), 8);
        assert_eq!(segment_count(1024 * mb, 0), 1);
        assert!(retryable(&AppError::Api(format!("{INTERRUPTED}，可重试继续"))));
        assert!(retryable(&AppError::Api("分段下载请求失败（HTTP 503 Service Unavailable）".into())));
        assert!(retryable(&AppError::Api("分段下载请求失败（HTTP 429 Too Many Requests）".into())));
        assert!(!retryable(&AppError::Api("分段下载请求失败（HTTP 403 Forbidden）".into())));
        assert!(!retryable(&AppError::Cancelled));
    }

    #[test]
    fn saved_queue_restores_as_paused() {
        let json = r#"[{"task":{"id":"1","name":"a.txt","direction":"upload","driveId":"d","size":10,
            "transferred":4,"speed":9,"status":"running","path":"C:\\a.txt","hashing":true},
            "spec":{"type":"upload","src":"C:\\a.txt","parentFid":"d:root","name":"a.txt"}}]"#;
        let dir = std::env::temp_dir().join(format!("allpan-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("transfers.json");
        std::fs::write(&file, json).unwrap();
        let entries = load(&file);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(entries.len(), 1);
        let task = &entries[0].task;
        assert_eq!((task.status, task.speed, task.transferred, task.hashing), (Status::Paused, 0, 0, false));
    }
}

/// "HH:MM" → 当日分钟数；解析失败返回 None
fn parse_hhmm(text: &str) -> Option<u32> {
    let (h, m) = text.trim().split_once(':')?;
    let hour: u32 = h.trim().parse().ok()?;
    let minute: u32 = m.trim().parse().ok()?;
    (hour < 24 && minute < 60).then(|| hour * 60 + minute)
}

#[cfg(test)]
mod speed_window_tests {
    use super::*;

    #[test]
    fn parse_hhmm_forms() {
        assert_eq!(parse_hhmm("23:00"), Some(23 * 60));
        assert_eq!(parse_hhmm("0:05"), Some(5));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("abc"), None);
    }

    #[test]
    fn window_boundaries() {
        // 常规区间 [600, 1440)
        assert!(in_window(600, 600, 1440));
        assert!(in_window(700, 600, 1440));
        assert!(!in_window(599, 600, 1440));
        // 跨午夜区间 [1320, 480)：22:00 → 08:00
        assert!(in_window(23 * 60, 1320, 480));
        assert!(in_window(0, 1320, 480));
        assert!(in_window(7 * 60 + 59, 1320, 480));
        assert!(!in_window(8 * 60, 1320, 480));
        // start == end 表示空区间
        assert!(!in_window(600, 600, 600));
    }
}
