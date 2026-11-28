//! 跨盘聚合能力：并行搜索、回收站聚合、重复文件清理。
//!
//! 全部命令对已连接网盘**并行**执行（join_all 统一收集），
//! 单个网盘失败不影响其他结果——失败记录在 `failed` 里由前端展示。
//! 搜索/回收站调用各驱动的既有能力（search/list_trash，Unsupported 静默跳过）；
//! 重复清理按（文件名, 大小）跨盘全量对比，v1 不做内容哈希（需要拉取内容）。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use serde::Serialize;
use serde_json::json;
use tauri::{Emitter, State};

type DupIndex = std::sync::Mutex<BTreeMap<(String, u64), Vec<DuplicateFile>>>;

use crate::accounts::DriveManager;
use crate::drive::{Drive, DriveFile, DriveKind};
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

/// 跨盘并行搜索：每个网盘独立执行 search，Unsupported 的静默跳过
#[tauri::command]
pub async fn search_all(manager: State<'_, DriveManager>, keyword: String) -> Result<AggregatedSearch> {
    let keyword = keyword.trim().to_owned();
    if keyword.is_empty() {
        return Ok(AggregatedSearch { hits: Vec::new(), failed: Vec::new(), searched: 0 });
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
                .map_or(false, |e| is_rate_limit(&e.to_string()))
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
    Ok(AggregatedSearch { hits, failed, searched })
}

/// 跨盘回收站聚合：不支持回收站的网盘标记 supported=false
#[tauri::command]
pub async fn trash_all(manager: State<'_, DriveManager>) -> Result<Vec<TrashBucket>> {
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
    Ok(join_chunked(jobs.collect(), AGGREGATE_CONCURRENCY, AGGREGATE_BATCH_PAUSE).await)
}

/// 单网盘并发广度扫描：共享队列 + `workers` 个协程并行列目录。
/// 目录列表是网络 IO，并发是真实加速；完成判定用
/// "队列空 && 在飞任务 0"（其他 worker 可能正在列目录、还会往队列里塞子目录）。
/// 失败的目录跳过并记录首个错误，其余目录继续扫（部分结果优于全盘放弃）。
async fn walk_drive_concurrent(
    drive: Arc<dyn Drive>,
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
                        let outcome = drive.list(&fid).await;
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
/// 扫描期间每个网盘完成时发 `aggregate://duplicates-progress` 进度事件
#[tauri::command]
pub async fn duplicates_all(
    app: tauri::AppHandle,
    manager: State<'_, DriveManager>,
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
                let outcome = walk_drive_concurrent(drive, kind.root_fid(), DUP_WORKERS_PER_DRIVE).await;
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
