//! 跨盘聚合能力：并行搜索、回收站聚合、重复文件清理。
//!
//! 全部命令对已连接网盘**并行**执行（join_all 统一收集），
//! 单个网盘失败不影响其他结果——失败记录在 `failed` 里由前端展示。
//! 搜索/回收站调用各驱动的既有能力（search/list_trash，Unsupported 静默跳过）；
//! 重复清理按（文件名, 大小）跨盘全量对比，v1 不做内容哈希（需要拉取内容）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::Serialize;
use serde_json::json;
use tauri::{Emitter, State};

type DupIndex = std::sync::Mutex<BTreeMap<(String, u64), Vec<DuplicateFile>>>;

use crate::accounts::DriveManager;
use crate::drive::{Drive, DriveFile, DriveKind, ShareRecord};
use crate::error::Result;

/// 重复扫描的进度事件：每个网盘扫完发一次
pub const DUP_PROGRESS_EVENT: &str = "aggregate://duplicates-progress";

/// 全量树扫描的保护上限：条数与深度都封顶，防止巨型目录把应用拖死
const DUP_MAX_ITEMS_PER_DRIVE: usize = 20_000;
const DUP_MAX_DEPTH: usize = 12;
/// 每个网盘的并发目录列表数：2 个在多数云盘 API 限频内明显加速大目录扫描
const DUP_WORKERS_PER_DRIVE: usize = 2;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub drive_id: String,
    pub drive_name: String,
    pub kind_label: String,
    pub file: DriveFile,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFailure {
    pub drive_id: String,
    pub drive_name: String,
    pub message: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregatedSearch {
    pub hits: Vec<SearchHit>,
    pub failed: Vec<DriveFailure>,
    pub searched: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashBucket {
    pub drive_id: String,
    pub drive_name: String,
    pub kind_label: String,
    pub supported: bool,
    pub items: Vec<DriveFile>,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MySharesBucket {
    pub drive_id: String,
    pub drive_name: String,
    pub kind_label: String,
    pub kind: DriveKind,
    pub supported: bool,
    pub records: Vec<ShareRecord>,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregatedShares {
    pub buckets: Vec<MySharesBucket>,
}

/// 分享中心：聚合各网盘「我创建的分享」。5 分钟缓存（force=true 绕过）；
/// 单个网盘失败不影响其他结果；不支持的网盘 supported=false 由前端展示提示
#[tauri::command]
pub async fn shares_all(manager: State<'_, DriveManager>, force: bool) -> Result<AggregatedShares> {
    if !force {
        let guard = SHARES_CACHE.lock().expect("shares cache lock");
        if let Some((_, hit)) = guard.as_ref().filter(|(at, _)| at.elapsed() < SHARES_CACHE_TTL) {
            return Ok(hit.clone());
        }
    }
    let drives = resolved_drives(&manager).await;
    let jobs = drives.iter().map(|(drive_id, drive_name, kind_label, kind, drive)| {
        let drive_id = drive_id.clone();
        let drive_name = drive_name.clone();
        let kind_label = kind_label.clone();
        let kind = *kind;
        let drive = drive.clone();
        async move {
            let outcome = drive.list_my_shares().await;
            let (supported, records, error) = match outcome {
                Ok(records) => (true, records, None),
                Err(crate::error::AppError::Unsupported(_)) => (false, Vec::new(), None),
                Err(e) => (true, Vec::new(), Some(e.to_string())),
            };
            MySharesBucket { drive_id, drive_name, kind_label, kind, supported, records, error }
        }
    });
    let buckets = join_chunked(jobs.collect(), AGGREGATE_CONCURRENCY, AGGREGATE_BATCH_PAUSE).await;
    let result = AggregatedShares { buckets };
    *SHARES_CACHE.lock().expect("shares cache lock") = Some((Instant::now(), result.clone()));
    Ok(result)
}

/// 取消一个网盘上的分享（分享中心调用）；取消后分享中心缓存整体失效
#[tauri::command]
pub async fn cancel_share(manager: State<'_, DriveManager>, drive_id: String, share_ids: Vec<String>) -> Result<()> {
    manager.drive(&drive_id).await?.cancel_shares(&share_ids).await?;
    *SHARES_CACHE.lock().expect("shares cache lock") = None;
    Ok(())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateFile {
    pub drive_id: String,
    pub drive_name: String,
    pub fid: String,
    pub name: String,
    pub size: u64,
    pub time: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateGroup {
    /// 分组键：小写文件名 + 字节大小
    pub key: String,
    pub files: Vec<DuplicateFile>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicatesReport {
    pub groups: Vec<DuplicateGroup>,
    pub scanned: usize,
    pub failed: Vec<DriveFailure>,
}

/// 枚举已连接网盘并解析出驱动实例（并行），解析失败的直接丢弃
type ResolvedDrive = (String, String, String, DriveKind, Arc<dyn Drive>);

async fn resolved_drives(manager: &DriveManager) -> Vec<ResolvedDrive> {
    let accounts = manager.list();
    let jobs = accounts.into_iter().map(|account| async move {
        let label = account.kind.label().to_owned();
        let drive = manager.drive(&account.id).await.ok()?;
        Some((account.id, account.name, label, account.kind, drive))
    });
    join_all(jobs).await.into_iter().flatten().collect()
}

/// 聚合命令的分批并发数：一次同时打 2 个网盘，批间稍作间隔，
/// 避免一次性并发打满所有网盘触发限频（阿里云盘实测 TooManyRequests）
const AGGREGATE_CONCURRENCY: usize = 2;
const AGGREGATE_BATCH_PAUSE: Duration = Duration::from_millis(400);
/// 限频失败的重试延迟
const RATE_RETRY_DELAY: Duration = Duration::from_millis(2500);

/// 常见限频错误特征（各网盘文案不同，做包含匹配）
fn is_rate_limit(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("too many")
        || lower.contains("toomanyrequests")
        || lower.contains("429")
        || lower.contains("频")
        || lower.contains("rate limit")
}

/// 把任务分批执行：每批 `chunk` 个并发，批间停顿 `pause`；
/// 兼顾速度与限频，替代一次性全量并发
async fn join_chunked<F: std::future::Future>(
    mut jobs: Vec<F>,
    chunk: usize,
    pause: Duration,
) -> Vec<F::Output> {
    let mut out = Vec::with_capacity(jobs.len());
    let mut first = true;
    while !jobs.is_empty() {
        if !first {
            tokio::time::sleep(pause).await;
        }
        first = false;
        let end = jobs.len().min(chunk);
        let batch: Vec<F> = jobs.drain(0..end).collect();
        out.extend(join_all(batch).await);
    }
    out
}

// ---------------- 空间分析（容量中心） ----------------

/// 大文件榜的一项
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceFile {
    pub fid: String,
    pub name: String,
    pub size: u64,
}

/// 类型分布的一项
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceType {
    pub label: String,
    pub size: u64,
    pub count: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceBucket {
    pub drive_id: String,
    pub drive_name: String,
    pub kind_label: String,
    pub total_size: u64,
    pub file_count: usize,
    pub types: Vec<SpaceType>,
    /// 占用最大的文件，每盘前 50 个
    pub top: Vec<SpaceFile>,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregatedSpace {
    pub drives: Vec<SpaceBucket>,
}

/// 扩展名 → 分类。覆盖常见后缀即可，其余归「其他」
fn file_category(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "ts" | "webm" | "m4v" | "rmvb" | "3gp" => "视频",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" | "tiff" | "svg" => "图片",
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "wma" | "ape" => "音频",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv" | "epub" | "mobi" => "文档",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" => "压缩包",
        "exe" | "msi" | "apk" | "dmg" | "iso" | "deb" | "rpm" => "安装包",
        _ => "其他",
    }
}

/// 空间分析：聚合各网盘的容量占用——类型分布 + 大文件榜。
/// 树数据与重复清理共用（DUP_TREES 10 分钟缓存），扫描过重复清理后这里是零请求秒开
#[tauri::command]
pub async fn space_all(manager: State<'_, DriveManager>, force: bool) -> Result<AggregatedSpace> {
    let drives = resolved_drives(&manager).await;
    let jobs: Vec<_> = drives
        .into_iter()
        .map(|(drive_id, drive_name, kind_label, kind, drive)| async move {
            match dup_trees_get(&drive_id).filter(|_| !force) {
                Some(files) => space_bucket(&drive_id, &drive_name, &kind_label, &files),
                None => match walk_drive_concurrent(drive, &drive_id, kind.root_fid(), 2).await {
                    Ok(files) => {
                        dup_trees_store(&drive_id, &files);
                        space_bucket(&drive_id, &drive_name, &kind_label, &files)
                    }
                    Err(e) => SpaceBucket {
                        drive_id,
                        drive_name,
                        kind_label,
                        total_size: 0,
                        file_count: 0,
                        types: Vec::new(),
                        top: Vec::new(),
                        error: Some(e),
                    },
                },
            }
        })
        .collect();
    let drives = join_chunked(jobs, AGGREGATE_CONCURRENCY, AGGREGATE_BATCH_PAUSE).await;
    Ok(AggregatedSpace { drives })
}

fn space_bucket(drive_id: &str, drive_name: &str, kind_label: &str, files: &[DriveFile]) -> SpaceBucket {
    // 类型分布 + 总量；空目录不算文件
    let mut order: Vec<&'static str> = Vec::new();
    let mut acc: BTreeMap<&'static str, (u64, usize)> = BTreeMap::new();
    let mut sized: Vec<&DriveFile> = files.iter().filter(|f| !f.is_dir).collect();
    for file in &sized {
        let size = file.size.unwrap_or(0);
        let category = file_category(&file.name);
        let entry = acc.entry(category).or_insert_with(|| {
            order.push(category);
            (0, 0)
        });
        entry.0 += size;
        entry.1 += 1;
    }
    let types = order
        .into_iter()
        .map(|label| {
            let (size, count) = acc[label];
            SpaceType { label: label.to_owned(), size, count }
        })
        .collect();
    // 大文件榜：按大小取前 50
    sized.sort_by_key(|f| std::cmp::Reverse(f.size.unwrap_or(0)));
    let top = sized
        .into_iter()
        .take(50)
        .map(|f| SpaceFile { fid: f.fid.clone(), name: f.name.clone(), size: f.size.unwrap_or(0) })
        .collect();
    SpaceBucket {
        drive_id: drive_id.to_owned(),
        drive_name: drive_name.to_owned(),
        kind_label: kind_label.to_owned(),
        total_size: files.iter().filter(|f| !f.is_dir).map(|f| f.size.unwrap_or(0)).sum(),
        file_count: files.iter().filter(|f| !f.is_dir).count(),
        types,
        top,
        error: None,
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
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

/// 跨盘并行搜索：每个网盘独立执行 search，Unsupported 的静默跳过。
/// 同一关键词 60 秒内直接复用缓存（force=true 的「重新搜索」绕过）
#[tauri::command]
pub async fn search_all(
    manager: State<'_, DriveManager>,
    keyword: String,
    force: bool,
) -> Result<AggregatedSearch> {
    let keyword = keyword.trim().to_owned();
    if keyword.is_empty() {
        return Ok(AggregatedSearch { hits: Vec::new(), failed: Vec::new(), searched: 0 });
    }
    if !force {
        let guard = SEARCH_CACHE.lock().expect("search cache lock");
        if let Some((_, hit)) = guard.get(&keyword).filter(|(at, _)| at.elapsed() < SEARCH_CACHE_TTL) {
            return Ok(hit.clone());
        }
    }
    let drives = resolved_drives(&manager).await;
    let searched = drives.len();
    let jobs = drives.iter().map(|(drive_id, drive_name, kind_label, _kind, drive)| {
        let keyword = keyword.clone();
        let drive = drive.clone();
        async move {
            let outcome = drive.search(&keyword).await;
            (drive_id.clone(), drive_name.clone(), kind_label.clone(), outcome)
        }
    });
    let mut results = join_chunked(jobs.collect(), AGGREGATE_CONCURRENCY, AGGREGATE_BATCH_PAUSE).await;
    // 限频的网盘退避后重试一轮（只重试一次，避免无限循环打限频接口）
    let retry = results
        .iter()
        .filter(|(_, _, _, outcome)| {
            outcome
                .as_ref()
                .err()
                .is_some_and(|e| is_rate_limit(&e.to_string()))
        })
        .map(|(id, _, _, _)| id.clone())
        .collect::<Vec<_>>();
    if !retry.is_empty() {
        tokio::time::sleep(RATE_RETRY_DELAY).await;
        let retry_jobs = drives
            .iter()
            .filter(|(id, _, _, _, _)| retry.contains(id))
            .map(|(drive_id, _, _, _, drive)| {
                let keyword = keyword.clone();
                let drive = drive.clone();
                async move {
                    let outcome = drive.search(&keyword).await;
                    (drive_id.clone(), outcome)
                }
            });
        let retried = join_all(retry_jobs).await;
        for (drive_id, outcome) in retried {
            if let Some(slot) = results.iter_mut().find(|(id, _, _, _)| *id == drive_id) {
                slot.3 = outcome;
            }
        }
    }
    let mut hits = Vec::new();
    let mut failed = Vec::new();
    for (drive_id, drive_name, kind_label, outcome) in results {
        match outcome {
            Ok(files) => {
                for file in files {
                    hits.push(SearchHit {
                        drive_id: drive_id.clone(),
                        drive_name: drive_name.clone(),
                        kind_label: kind_label.clone(),
                        file,
                    });
                }
            }
            Err(crate::error::AppError::Unsupported(_)) => {}
            Err(e) => failed.push(DriveFailure { drive_id, drive_name, message: e.to_string() }),
        }
    }
    let result = AggregatedSearch { hits, failed, searched };
    SEARCH_CACHE
        .lock()
        .expect("search cache lock")
        .insert(keyword, (Instant::now(), result.clone()));
    Ok(result)
}

/// 回收站聚合缓存：(采集时刻 Instant, 采集时刻墙钟 ms, 结果)。
/// 切换页面秒开缓存，避免每次进页全量重扫；恢复/清空后按盘失效
static TRASH_CACHE: Mutex<Option<(Instant, i64, Vec<TrashBucket>)>> = Mutex::new(None);
/// 缓存保鲜期：超过后进入页面自动重扫（数据最多旧 5 分钟）
const TRASH_CACHE_TTL: Duration = Duration::from_secs(300);

/// 搜索结果缓存：同一关键词 60 秒内直接复用（浏览文件时反复搜索同一词很常见；
/// force=true 的「重新搜索」绕过）。也是防频繁的一环：命中缓存就不打网盘接口
static SEARCH_CACHE: Mutex<BTreeMap<String, (Instant, AggregatedSearch)>> = Mutex::new(BTreeMap::new());
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(60);

/// 分享中心缓存：5 分钟保鲜；取消分享后整体失效
static SHARES_CACHE: Mutex<Option<(Instant, AggregatedShares)>> = Mutex::new(None);
const SHARES_CACHE_TTL: Duration = Duration::from_secs(300);

/// 重复清理的每盘文件树缓存：TTL 10 分钟。全盘树扫描是所有工具里最重的操作，
/// 增删改文件后按盘失效；这是对重复清理最大的提速，也是最大的防频繁手段
static DUP_TREES: Mutex<BTreeMap<String, (Instant, Vec<DriveFile>)>> = Mutex::new(BTreeMap::new());
const DUP_TREES_TTL: Duration = Duration::from_secs(600);

/// 删除/改名/移动/复制/上传后使对应盘的重复清理树缓存失效（commands 层调用）。
/// 同时清空该盘的目录列表缓存：walk 与同步扫描共用它，增删改后必须拿到新数据
pub(crate) fn invalidate_dup_trees(drive_id: &str) {
    DUP_TREES.lock().expect("dup trees lock").remove(drive_id);
    DIR_CACHE.lock().expect("dir cache lock").retain(|(id, _), _| id != drive_id);
}

/// 跨工具的目录列表缓存（key = 盘 + 目录 fid）：重复清理的全盘扫描和目录同步的
/// 远端扫描共用——同步紧跟着重复清理跑时，远端扫描近乎零请求。
/// TTL 60 秒；文件浏览不经此缓存（走 commands::list_files，保持实时）。
/// 命中直接返回；未命中调 drive.list 并写入
pub(crate) async fn cached_tree_list(drive: &dyn Drive, drive_id: &str, fid: &str) -> Result<Vec<DriveFile>> {
    {
        let guard = DIR_CACHE.lock().expect("dir cache lock");
        if let Some((_, files)) = guard
            .get(&(drive_id.to_owned(), fid.to_owned()))
            .filter(|(at, _)| at.elapsed() < DIR_CACHE_TTL)
        {
            return Ok(files.clone());
        }
    }
    let files = drive.list(fid).await?;
    DIR_CACHE
        .lock()
        .expect("dir cache lock")
        .insert((drive_id.to_owned(), fid.to_owned()), (Instant::now(), files.clone()));
    Ok(files)
}

fn dup_trees_get(drive_id: &str) -> Option<Vec<DriveFile>> {
    let guard = DUP_TREES.lock().expect("dup trees lock");
    guard
        .get(drive_id)
        .filter(|(at, _)| at.elapsed() < DUP_TREES_TTL)
        .map(|(_, files)| files.clone())
}

fn dup_trees_store(drive_id: &str, files: &[DriveFile]) {
    DUP_TREES
        .lock()
        .expect("dup trees lock")
        .insert(drive_id.to_owned(), (Instant::now(), files.to_vec()));
}

/// 目录列表缓存（key = 盘 + 目录 fid），被重复清理扫描与目录同步远端扫描共用
type DirCacheMap = BTreeMap<(String, String), (Instant, Vec<DriveFile>)>;
static DIR_CACHE: Mutex<DirCacheMap> = Mutex::new(BTreeMap::new());
const DIR_CACHE_TTL: Duration = Duration::from_secs(60);

/// 失效聚合回收站缓存（恢复/清空/彻底删除后由变更命令调用）。
/// 任一盘的数据变更后整体过期：若只摘除该盘条目，缓存命中时
/// 该盘会从列表里「消失」而非显示为空，误导用户。
pub(crate) fn invalidate_trash_cache(_drive_id: &str) {
    let mut guard = TRASH_CACHE.lock().expect("trash cache lock");
    if let Some((at, fetched_at, _buckets)) = guard.as_mut() {
        *at = Instant::now() - TRASH_CACHE_TTL;
        *fetched_at = 0;
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashAllResult {
    pub buckets: Vec<TrashBucket>,
    /// 数据采集时刻（Unix 毫秒）；前端据此显示「数据来自 N 秒前」
    pub fetched_at: i64,
}

/// 跨盘回收站聚合：`force=false` 时 5 分钟内的缓存直接返回（切页秒开）；
/// `force=true` 强制重扫（刷新按钮）
#[tauri::command]
pub async fn trash_all(
    manager: State<'_, DriveManager>,
    force: bool,
) -> Result<TrashAllResult> {
    if !force {
        let guard = TRASH_CACHE.lock().expect("trash cache lock");
        if let Some((at, fetched_at, buckets)) = guard.as_ref()
            && at.elapsed() < TRASH_CACHE_TTL {
                return Ok(TrashAllResult { buckets: buckets.clone(), fetched_at: *fetched_at });
            }
    }
    let drives = resolved_drives(&manager).await;
    let jobs = drives.iter().map(|(drive_id, drive_name, kind_label, _kind, drive)| {
        let drive_id = drive_id.clone();
        let drive_name = drive_name.clone();
        let drive = drive.clone();
        async move {
            let outcome = drive.list_trash().await;
            let (supported, items, error) = match outcome {
                Ok(items) => (true, items, None),
                Err(crate::error::AppError::Unsupported(_)) => (false, Vec::new(), None),
                Err(e) => (true, Vec::new(), Some(e.to_string())),
            };
            TrashBucket { drive_id, drive_name, kind_label: kind_label.clone(), supported, items, error }
        }
    });
    let buckets = join_chunked(jobs.collect(), AGGREGATE_CONCURRENCY, AGGREGATE_BATCH_PAUSE).await;
    let fetched_at = chrono::Utc::now().timestamp_millis();
    *TRASH_CACHE.lock().expect("trash cache lock") = Some((Instant::now(), fetched_at, buckets.clone()));
    Ok(TrashAllResult { buckets, fetched_at })
}

/// 单网盘并发广度扫描：共享队列 + `workers` 个协程并行列目录。
/// 目录列表是网络 IO，并发是真实加速；完成判定用
/// "队列空 && 在飞任务 0"（其他 worker 可能正在列目录、还会往队列里塞子目录）。
/// 失败的目录跳过并记录首个错误，其余目录继续扫（部分结果优于全盘放弃）。
async fn walk_drive_concurrent(
    drive: Arc<dyn Drive>,
    drive_id: &str,
    root: &str,
    workers: usize,
) -> std::result::Result<Vec<DriveFile>, String> {
    struct Walk {
        queue: std::collections::VecDeque<(String, usize)>,
        visited: BTreeMap<String, ()>,
        files: Vec<DriveFile>,
        in_flight: usize,
        first_error: Option<String>,
    }
    let drive_id = drive_id.to_owned();
    let state = Arc::new(std::sync::Mutex::new(Walk {
        queue: std::collections::VecDeque::from([(root.to_owned(), 0usize)]),
        visited: BTreeMap::new(),
        files: Vec::new(),
        in_flight: 0,
        first_error: None,
    }));

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let state = Arc::clone(&state);
        let drive = drive.clone();
        let drive_id = drive_id.clone();
        handles.push(tokio::spawn(async move {
            loop {
                // 取一个待列目录；队列空且没有在飞任务时，本盘扫描完成、退出
                enum Next {
                    Folder(String, usize),
                    Wait,
                    Done,
                }
                let next = {
                    let mut st = state.lock().expect("walk lock");
                    match st.queue.pop_front() {
                        Some(item) => {
                            st.in_flight += 1;
                            Next::Folder(item.0, item.1)
                        }
                        None => {
                            if st.in_flight == 0 {
                                Next::Done
                            } else {
                                // 还有 worker 在列目录（会往队列塞子目录），稍等再取
                                Next::Wait
                            }
                        }
                    }
                };
                match next {
                    Next::Folder(fid, depth) => {
                        if depth > DUP_MAX_DEPTH {
                            let mut st = state.lock().expect("walk lock");
                            st.in_flight -= 1;
                            continue;
                        }
                        // 走跨工具共享的目录缓存：与目录同步的远端扫描互惠
                        let outcome = cached_tree_list(drive.as_ref(), &drive_id, &fid).await;
                        let mut st = state.lock().expect("walk lock");
                        st.in_flight -= 1;
                        match outcome {
                            Err(e) => {
                                if st.first_error.is_none() {
                                    st.first_error = Some(e.to_string());
                                }
                            }
                            Ok(files) => {
                                for file in files {
                                    if st.files.len() >= DUP_MAX_ITEMS_PER_DRIVE {
                                        break;
                                    }
                                    if file.is_dir {
                                        if !st.visited.contains_key(&file.fid) {
                                            st.visited.insert(file.fid.clone(), ());
                                            st.queue.push_back((file.fid.clone(), depth + 1));
                                        }
                                    } else {
                                        st.files.push(file);
                                    }
                                }
                            }
                        }
                    }
                    Next::Wait => {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    Next::Done => break,
                }
            }
        }));
    }
    for handle in handles {
        handle.await.expect("扫描 worker 不应 panic");
    }
    let st = Arc::try_unwrap(state).ok().expect("walk lock").into_inner().expect("walk lock");
    if let Some(error) = st.first_error {
        return Err(error);
    }
    Ok(st.files)
}

/// 跨盘重复文件清理：全盘并发扫描 +（文件名, 大小）增量折叠分组，只保留 ≥2 份的组。
/// 每盘的文件树带 10 分钟缓存：命中直接折叠不发请求（增删改文件后按盘失效）；
/// force=true 绕过缓存重新扫描。扫描期间每个网盘完成时发进度事件
#[tauri::command]
pub async fn duplicates_all(
    app: tauri::AppHandle,
    manager: State<'_, DriveManager>,
    force: bool,
) -> Result<DuplicatesReport> {
    let drives = resolved_drives(&manager).await;
    let total = drives.len();
    // 共享索引：扫描完的盘立即折叠进索引（比对与扫描重叠，而非扫完再串行比对）
    let index: Arc<DupIndex> = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let scanned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let jobs = drives
        .into_iter()
        .map(|(drive_id, drive_name, _label, kind, drive)| {
            let index = Arc::clone(&index);
            let scanned = Arc::clone(&scanned);
            let completed = Arc::clone(&completed);
            let app = app.clone();
            async move {
                // 树缓存命中：直接折叠，不发任何网盘请求
                if !force && let Some(files) = dup_trees_get(&drive_id) {
                    scanned.fetch_add(files.len(), std::sync::atomic::Ordering::Relaxed);
                    let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let _ = app.emit(
                        DUP_PROGRESS_EVENT,
                        json!({
                            "total": total,
                            "completed": done,
                            "scanned": scanned.load(std::sync::atomic::Ordering::Relaxed),
                            "driveId": drive_id,
                            "driveName": drive_name,
                            "ok": true,
                        }),
                    );
                    let mut fold = index.lock().expect("dup index lock");
                    for file in files {
                        let key = (file.name.to_lowercase(), file.size.unwrap_or(0));
                        fold.entry(key).or_default().push(DuplicateFile {
                            drive_id: drive_id.clone(),
                            drive_name: drive_name.clone(),
                            fid: file.fid.clone(),
                            name: file.name.clone(),
                            size: file.size.unwrap_or(0),
                            time: file.time.clone(),
                        });
                    }
                    return None;
                }
                let outcome = walk_drive_concurrent(drive, &drive_id, kind.root_fid(), DUP_WORKERS_PER_DRIVE).await;
                let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let scanned_now = scanned.load(std::sync::atomic::Ordering::Relaxed);
                // 每个网盘扫完即发进度事件，前端实时更新进度条
                let _ = app.emit(
                    DUP_PROGRESS_EVENT,
                    json!({
                        "total": total,
                        "completed": done,
                        "scanned": scanned_now,
                        "driveId": drive_id,
                        "driveName": drive_name,
                        "ok": outcome.is_ok(),
                    }),
                );
                match outcome {
                    Ok(files) => {
                        dup_trees_store(&drive_id, &files);
                        scanned.fetch_add(files.len(), std::sync::atomic::Ordering::Relaxed);
                        let mut fold = index.lock().expect("dup index lock");
                        for file in files {
                            let key = (file.name.to_lowercase(), file.size.unwrap_or(0));
                            fold.entry(key).or_default().push(DuplicateFile {
                                drive_id: drive_id.clone(),
                                drive_name: drive_name.clone(),
                                fid: file.fid.clone(),
                                name: file.name.clone(),
                                size: file.size.unwrap_or(0),
                                time: file.time.clone(),
                            });
                        }
                        None
                    }
                    Err(message) => Some((drive_id, drive_name, message)),
                }
            }
        });
    let failures = join_all(jobs).await;
    let mut failed = Vec::new();
    for failure in failures.into_iter().flatten() {
        failed.push(DriveFailure { drive_id: failure.0, drive_name: failure.1, message: failure.2 });
    }
    let scanned = scanned.load(std::sync::atomic::Ordering::Relaxed);
    let index = Arc::try_unwrap(index).ok().expect("dup index lock").into_inner().expect("dup index lock");
    let groups = index
        .into_iter()
        .filter(|(_, files)| files.len() >= 2)
        .map(|((name, size), files)| DuplicateGroup { key: format!("{name} · {}", human_size(size)), files })
        .collect();
    Ok(DuplicatesReport { groups, scanned, failed })
}
