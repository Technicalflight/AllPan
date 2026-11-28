//! 跨盘聚合能力：并行搜索、回收站聚合、重复文件清理。
//!
//! 全部命令对已连接网盘**并行**执行（join_all 统一收集），
//! 单个网盘失败不影响其他结果——失败记录在 `failed` 里由前端展示。
//! 搜索/回收站调用各驱动的既有能力（search/list_trash，Unsupported 静默跳过）；
//! 重复清理按（文件名, 大小）跨盘全量对比，v1 不做内容哈希（需要拉取内容）。

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::future::join_all;
use serde::Serialize;
use tauri::State;

use crate::accounts::DriveManager;
use crate::drive::{Drive, DriveFile, DriveKind};
use crate::error::Result;

/// 全量树扫描的保护上限：条数与深度都封顶，防止巨型目录把应用拖死
const DUP_MAX_ITEMS_PER_DRIVE: usize = 20_000;
const DUP_MAX_DEPTH: usize = 12;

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
async fn resolved_drives(manager: &DriveManager) -> Vec<(String, String, String, DriveKind, Arc<dyn Drive>)> {
    let accounts = manager.list();
    let jobs = accounts.into_iter().map(|account| async move {
        let label = account.kind.label().to_owned();
        let drive = manager.drive(&account.id).await.ok()?;
        Some((account.id, account.name, label, account.kind, drive))
    });
    join_all(jobs).await.into_iter().flatten().collect()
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
    let jobs = drives
        .into_iter()
        .map(|(drive_id, drive_name, kind_label, _kind, drive)| {
            let keyword = keyword.clone();
            async move {
                let outcome = drive.search(&keyword).await;
                (drive_id, drive_name, kind_label, outcome)
            }
        });
    let results = join_all(jobs).await;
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
    let jobs = drives
        .into_iter()
        .map(|(drive_id, drive_name, kind_label, _kind, drive)| async move {
            let outcome = drive.list_trash().await;
            let (supported, items, error) = match outcome {
                Ok(items) => (true, items, None),
                Err(crate::error::AppError::Unsupported(_)) => (false, Vec::new(), None),
                Err(e) => (true, Vec::new(), Some(e.to_string())),
            };
            TrashBucket { drive_id, drive_name, kind_label, supported, items, error }
        });
    Ok(join_all(jobs).await)
}

/// 递归收集一个网盘的全量文件（带保护上限）
async fn walk_drive(drive: &Arc<dyn Drive>, root: &str) -> std::result::Result<Vec<DriveFile>, String> {
    let mut out: Vec<DriveFile> = Vec::new();
    let mut queue: Vec<(String, usize)> = vec![(root.to_owned(), 0)];
    let mut visited: BTreeMap<String, ()> = BTreeMap::new();
    while let Some((fid, depth)) = queue.pop() {
        if depth > DUP_MAX_DEPTH || out.len() >= DUP_MAX_ITEMS_PER_DRIVE || visited.contains_key(&fid) {
            continue;
        }
        visited.insert(fid.clone(), ());
        let files = drive.list(&fid).await.map_err(|e| e.to_string())?;
        for file in files {
            if file.is_dir {
                if out.len() < DUP_MAX_ITEMS_PER_DRIVE {
                    queue.push((file.fid.clone(), depth + 1));
                }
            } else {
                out.push(file);
                if out.len() >= DUP_MAX_ITEMS_PER_DRIVE {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

/// 跨盘重复文件清理：全盘扫描 +（文件名, 大小）分组，只保留有 ≥2 份的组
#[tauri::command]
pub async fn duplicates_all(manager: State<'_, DriveManager>) -> Result<DuplicatesReport> {
    let drives = resolved_drives(&manager).await;
    let jobs = drives
        .into_iter()
        .map(|(drive_id, drive_name, _label, kind, drive)| async move {
            let outcome = walk_drive(&drive, kind.root_fid()).await;
            (drive_id, drive_name, outcome)
        });
    let results = join_all(jobs).await;
    let mut failed = Vec::new();
    let mut index: BTreeMap<(String, u64), Vec<DuplicateFile>> = BTreeMap::new();
    let mut scanned = 0usize;
    for (drive_id, drive_name, outcome) in results {
        match outcome {
            Ok(files) => {
                scanned += files.len();
                for file in files {
                    let key = (file.name.to_lowercase(), file.size.unwrap_or(0));
                    index.entry(key).or_default().push(DuplicateFile {
                        drive_id: drive_id.clone(),
                        drive_name: drive_name.clone(),
                        fid: file.fid.clone(),
                        name: file.name.clone(),
                        size: file.size.unwrap_or(0),
                        time: file.time.clone(),
                    });
                }
            }
            Err(message) => failed.push(DriveFailure { drive_id, drive_name, message }),
        }
    }
    let groups = index
        .into_iter()
        .filter(|(_, files)| files.len() >= 2)
        .map(|((name, size), files)| DuplicateGroup { key: format!("{name} · {}", human_size(size)), files })
        .collect();
    Ok(DuplicatesReport { groups, scanned, failed })
}
