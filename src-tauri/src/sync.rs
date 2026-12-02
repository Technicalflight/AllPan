//! 目录同步与备份：本地目录 ↔ 网盘目录的单向/双向增量同步。
//!
//! 设计：
//! - 扫描：本地 std::fs 全量走 spawn_blocking；远端按目录 BFS（复用 drive.list），
//!   两边都有条目/深度上限，防止误配根目录把扫描跑成全盘遍历
//! - 增量对比：相对路径为键；内容变化 = 大小不同 或 对端修改时间更新（60s 容差，
//!   抵消各网盘时间精度/时区抖动）。远端时间来自 DriveFile.time（分钟精度）
//! - 执行：上传/下载走驱动原语 drive.upload / download_link 直传（不进传输队列，
//!   同步是一次性事务，完成后统一报数）；删除按 mirror 开关
//! - 冲突：NewerWins（本地优先）| KeepBoth（远端副本下到「(冲突 日期)」后缀文件）
//! - 调度：30s 心跳检查 due 任务；同一任务同时只有一个实例在跑

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio_util::sync::CancellationToken;

use crate::drive::{Drive, UploadCtx, UploadProgress};
use crate::error::{AppError, Result};

/// 扫描上限：本地/远端单任务最多纳入的文件数，超过即报错（防误配根目录）
const MAX_ENTRIES: usize = 50_000;
/// 扫描深度上限
const MAX_DEPTH: usize = 24;
/// 时间比较容差（秒）：两侧时钟/精度不同，60s 内视为「没变」
const MTIME_TOLERANCE_SECS: i64 = 60;
/// 调度心跳：每 30s 检查一次到期任务
const TICK: Duration = Duration::from_secs(30);
pub const EVENT: &str = "sync://progress";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncDirection {
    /// 本地 → 网盘（备份）
    Upload,
    /// 网盘 → 本地
    Download,
    /// 双向
    TwoWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncConflict {
    /// 较新的一方覆盖（mtime 打平时本地优先）
    NewerWins,
    /// 两边都保留：远端较新副本下载到「(冲突 日期)」后缀文件，本地文件不动
    KeepBoth,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncCounts {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted_remote: u32,
    pub deleted_local: u32,
    pub failed: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncTask {
    pub id: String,
    pub name: String,
    pub drive_id: String,
    /// 网盘侧目录 fid（路径型网盘 fid 就是路径）
    pub remote_fid: String,
    /// 本地目录绝对路径
    pub local_dir: String,
    pub direction: SyncDirection,
    /// 对端多出的文件是否跟着删（镜像）；false = 只增不删
    pub mirror: bool,
    pub conflict: SyncConflict,
    /// 定时间隔（分钟）；0 = 仅手动
    pub interval_min: u32,
    pub enabled: bool,
    /// 上次运行完成时刻（Unix 毫秒）
    pub last_run: i64,
    /// 上次运行结果摘要（成功含计数，失败含错误）
    pub last_result: Option<String>,
    pub last_counts: Option<SyncCounts>,
}

impl Default for SyncTask {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            drive_id: String::new(),
            remote_fid: String::new(),
            local_dir: String::new(),
            direction: SyncDirection::Upload,
            mirror: false,
            conflict: SyncConflict::NewerWins,
            interval_min: 0,
            enabled: true,
            last_run: 0,
            last_result: None,
            last_counts: None,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgress {
    pub task_id: String,
    pub task_name: String,
    /// scan | plan | upload | download | delete | done | error
    pub phase: String,
    pub message: String,
    pub counts: Option<SyncCounts>,
}

struct LocalFile {
    size: u64,
    /// 修改时间（Unix 毫秒）
    mtime: i64,
}

#[derive(Clone)]
struct RemoteFile {
    fid: String,
    size: u64,
    /// DriveFile.time 显示串解析出的毫秒时间戳；解析不了为 0
    mtime: i64,
}

pub struct SyncManager {
    app: AppHandle,
    path: PathBuf,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    tasks: Vec<SyncTask>,
    running: HashSet<String>,
}

impl SyncManager {
    pub fn new(app: AppHandle, data_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let path = data_dir.join("sync.json");
        let tasks: Vec<SyncTask> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(_) => Vec::new(),
        };
        Ok(Self { app, path, inner: Mutex::new(Inner { tasks, running: HashSet::new() }) })
    }

    fn persist(&self, tasks: &[SyncTask]) -> Result<(), AppError> {
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(tasks).map_err(|e| AppError::Internal(e.to_string()))?)
            .map_err(|e| AppError::Internal(format!("写入 sync.json 失败：{e}")))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| AppError::Internal(format!("写入 sync.json 失败：{e}")))?;
        Ok(())
    }

    fn emit(&self, progress: SyncProgress) {
        let _ = self.app.emit(EVENT, &progress);
    }

    /// 心跳里挑出到期的任务（enabled + 定时 + 到点 + 不在跑）
    fn due_tasks(&self) -> Vec<SyncTask> {
        let now = chrono::Utc::now().timestamp_millis();
        let inner = self.inner.lock().expect("sync lock");
        inner
            .tasks
            .iter()
            .filter(|t| {
                t.enabled
                    && t.interval_min > 0
                    && !inner.running.contains(&t.id)
                    && now - t.last_run >= (t.interval_min as i64) * 60_000
            })
            .cloned()
            .collect()
    }

    /// 启动定时调度循环
    pub fn start(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                for task in me.due_tasks() {
                    let me2 = Arc::clone(&me);
                    tauri::async_runtime::spawn(async move {
                        let _ = me2.run(&task.id).await;
                    });
                }
                tokio::time::sleep(TICK).await;
            }
        });
    }

    // ---------- 任务增删改查（命令调用） ----------

    pub fn list(&self) -> Vec<SyncTask> {
        self.inner.lock().expect("sync lock").tasks.clone()
    }

    /// 新增或按 id 更新；返回保存后的任务
    pub fn save(&self, mut task: SyncTask) -> Result<SyncTask, AppError> {
        task.name = task.name.trim().to_owned();
        if task.name.is_empty() {
            return Err(AppError::Invalid("请填写任务名称".into()));
        }
        let dir = PathBuf::from(task.local_dir.trim());
        // 与执行层同一道校验：绝对路径且不含 ..，防止把同步范围指到任意目录
        if !dir.is_absolute() || dir.components().any(|c| c == std::path::Component::ParentDir) {
            return Err(AppError::Invalid("本地目录必须是绝对路径".into()));
        }
        task.local_dir = dir.to_string_lossy().into_owned();
        task.remote_fid = task.remote_fid.trim().to_owned();
        let mut inner = self.inner.lock().expect("sync lock");
        let running = inner.running.contains(&task.id);
        if task.id.is_empty() {
            task.id = format!("sync-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            inner.tasks.push(task.clone());
        } else if let Some(existing) = inner.tasks.iter_mut().find(|t| t.id == task.id) {
            // 运行中任务不允许改（改了会跟执行中的快照打架）
            if running {
                return Err(AppError::Invalid("任务正在同步中，稍后再改".into()));
            }
            let (last_run, last_result, last_counts) = (existing.last_run, existing.last_result.clone(), existing.last_counts.clone());
            task.last_run = last_run;
            task.last_result = last_result;
            task.last_counts = last_counts;
            *existing = task.clone();
        } else {
            return Err(AppError::Invalid("任务不存在".into()));
        }
        self.persist(&inner.tasks)?;
        Ok(task)
    }

    pub fn remove(&self, id: &str) -> Result<(), AppError> {
        let mut inner = self.inner.lock().expect("sync lock");
        if inner.running.contains(id) {
            return Err(AppError::Invalid("任务正在同步中，不能删除".into()));
        }
        let before = inner.tasks.len();
        inner.tasks.retain(|t| t.id != id);
        if inner.tasks.len() == before {
            return Err(AppError::Invalid("任务不存在".into()));
        }
        self.persist(&inner.tasks)?;
        Ok(())
    }

    /// 手动触发：返回 false 表示已在跑/不存在
    pub fn run_now(self: &Arc<Self>, id: &str) -> bool {
        let task = {
            let inner = self.inner.lock().expect("sync lock");
            if inner.running.contains(id) {
                return false;
            }
            inner.tasks.iter().find(|t| t.id == id).cloned()
        };
        match task {
            Some(task) => {
                let me = Arc::clone(self);
                tauri::async_runtime::spawn(async move {
                    let _ = me.run(&task.id).await;
                });
                true
            }
            None => false,
        }
    }

    // ---------- 执行 ----------

    /// 运行一个同步任务：扫描 → 计划 → 执行 → 落盘结果 → 发事件。
    /// 全程持 running 标记，失败不回滚已执行的文件（增量语义：下次运行补齐）
    pub async fn run(self: &Arc<Self>, id: &str) -> Result<SyncCounts, AppError> {
        let (task_name, task) = {
            let mut inner = self.inner.lock().expect("sync lock");
            let task = inner
                .tasks
                .iter()
                .find(|t| t.id == id)
                .cloned()
                .ok_or_else(|| AppError::Invalid("任务不存在".into()))?;
            if !inner.running.insert(id.to_owned()) {
                return Err(AppError::Invalid("任务已在同步中".into()));
            }
            (task.name.clone(), task)
        };
        let guard = RunGuard { manager: Arc::clone(self), id: id.to_owned() };
        let result = self.run_inner(&task, &task_name).await;
        guard.release();

        // 结果落盘（任务可能已被删）
        let (summary, counts, ok) = match &result {
            Ok(counts) => {
                let summary = format!(
                    "上传 {} · 下载 {} · 删远端 {} · 删本地 {} · 失败 {}",
                    counts.uploaded, counts.downloaded, counts.deleted_remote, counts.deleted_local, counts.failed
                );
                (summary, Some(counts.clone()), true)
            }
            Err(e) => (e.to_string(), None, false),
        };
        {
            let mut inner = self.inner.lock().expect("sync lock");
            if let Some(task) = inner.tasks.iter_mut().find(|t| t.id == id) {
                task.last_run = chrono::Utc::now().timestamp_millis();
                task.last_result = Some(if ok { format!("✔ {summary}") } else { format!("✘ {summary}") });
                task.last_counts = counts.clone();
            }
            let _ = self.persist(&inner.tasks);
        }
        self.emit(SyncProgress {
            task_id: id.to_owned(),
            task_name,
            phase: if ok { "done".into() } else { "error".into() },
            message: summary,
            counts,
        });
        result
    }

    async fn run_inner(&self, task: &SyncTask, task_name: &str) -> Result<SyncCounts, AppError> {
        let mut counts = SyncCounts::default();
        let drive = self.app.state::<crate::accounts::DriveManager>().drive(&task.drive_id).await?;
        let local_dir = PathBuf::from(&task.local_dir);
        if !local_dir.is_dir() {
            return Err(AppError::Invalid(format!("本地目录不存在：{}", task.local_dir)));
        }

        self.emit(SyncProgress {
            task_id: task.id.clone(),
            task_name: task_name.to_owned(),
            phase: "scan".into(),
            message: "正在扫描本地与网盘目录…".into(),
            counts: None,
        });
        let local = scan_local(&local_dir).await?;
        // 远端扫描走跨工具共享的目录缓存：重复清理刚扫过的盘，这里近乎零请求
        let remote = scan_remote(drive.as_ref(), &task.drive_id, &task.remote_fid).await?;

        let do_upload = matches!(task.direction, SyncDirection::Upload | SyncDirection::TwoWay);
        let do_download = matches!(task.direction, SyncDirection::Download | SyncDirection::TwoWay);

        // ---------- 计划 ----------
        let mut uploads: Vec<(PathBuf, String, u64)> = Vec::new(); // (本地路径, 相对路径, 大小)
        let mut downloads: Vec<(RemoteFile, String)> = Vec::new(); // (远端文件, 相对路径)
        let mut delete_remote: Vec<String> = Vec::new();
        let mut delete_local: Vec<PathBuf> = Vec::new();

        for (rel, l) in &local {
            let r = remote.get(rel);
            let want_upload = match r {
                None => true,
                Some(r) => r.size != l.size || (l.mtime > r.mtime + MTIME_TOLERANCE_SECS * 1000),
            };
            if !want_upload || !do_upload {
                continue;
            }
            if do_download {
                // 双向且远端也「更新」（大小不同但时间打平/更新）→ 冲突
                if let Some(r) = r {
                    let local_newer = l.mtime > r.mtime + MTIME_TOLERANCE_SECS * 1000;
                    let remote_newer = r.mtime > l.mtime + MTIME_TOLERANCE_SECS * 1000;
                    if r.size != l.size && remote_newer && !local_newer {
                        continue; // 远端明确更新，归入下载计划
                    }
                    if (r.size != l.size && !local_newer && !remote_newer)
                        || (local_newer && remote_newer)
                    {
                        match task.conflict {
                            // 本地优先：直接覆盖上传
                            SyncConflict::NewerWins => {}
                            // 两边都留：远端副本下到冲突后缀文件，本地不动
                            SyncConflict::KeepBoth => {
                                downloads.push((r.clone(), conflict_name(rel)));
                                continue;
                            }
                        }
                    }
                }
            }
            uploads.push((local_dir.join(rel), rel.clone(), l.size));
        }
        for (rel, r) in &remote {
            let l = local.get(rel);
            let want_download = match l {
                None => true,
                Some(l) => r.size != l.size || (r.mtime > l.mtime + MTIME_TOLERANCE_SECS * 1000),
            };
            if !want_download || !do_download {
                continue;
            }
            if do_upload {
                // 双向时本地明确更新的已在上面排进上传，这里跳过避免两边同时动
                if let Some(l) = l {
                    let local_newer = l.mtime > r.mtime + MTIME_TOLERANCE_SECS * 1000;
                    let remote_newer = r.mtime > l.mtime + MTIME_TOLERANCE_SECS * 1000;
                    if r.size == l.size && local_newer && !remote_newer {
                        continue;
                    }
                    // KeepBoth 时本地的较新版本已在冲突分支处理过；这里只处理远端明确更新的
                    if local_newer && !remote_newer && r.size != l.size {
                        continue;
                    }
                }
            }
            downloads.push((r.clone(), rel.clone()));
        }
        // 镜像删除：对端不存在的文件
        if task.mirror {
            if do_upload {
                for (rel, r) in &remote {
                    if !local.contains_key(rel) {
                        delete_remote.push(r.fid.clone());
                    }
                }
            }
            if do_download {
                for rel in local.keys() {
                    if !remote.contains_key(rel) {
                        delete_local.push(local_dir.join(rel));
                    }
                }
            }
        }

        self.emit(SyncProgress {
            task_id: task.id.clone(),
            task_name: task_name.to_owned(),
            phase: "plan".into(),
            message: format!(
                "待上传 {} · 待下载 {} · 待删远端 {} · 待删本地 {}",
                uploads.len(),
                downloads.len(),
                delete_remote.len(),
                delete_local.len()
            ),
            counts: None,
        });

        // ---------- 执行 ----------
        let total = uploads.len() + downloads.len() + delete_remote.len() + delete_local.len();
        let mut done = 0u32;
        // 下载客户端整个任务复用一个（构建一次；有代理走代理、无代理带公网 DNS 过滤）
        let download_http = {
            let builder = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .redirect(crate::drive::redirect_policy());
            let client = if crate::net_proxy::detect().is_some() {
                crate::net_proxy::apply(builder).build()
            } else {
                builder
                    .dns_resolver(Arc::new(crate::drive::PublicDnsResolver))
                    .build()
            };
            client.map_err(AppError::Network)?
        };

        // 上传：按远端父目录分组，父目录逐级建好
        if !uploads.is_empty() {
            let mut by_parent: BTreeMap<String, Vec<(PathBuf, String)>> = BTreeMap::new();
            for (path, rel, _) in uploads {
                let rel_dir = Path::new(&rel).parent().unwrap_or(Path::new("")).to_string_lossy().replace('\\', "/");
                let parent_fid = ensure_remote_dir(drive.as_ref(), &task.remote_fid, &rel_dir).await?;
                by_parent.entry(parent_fid).or_default().push((path, rel));
            }
            for (parent_fid, files) in by_parent {
                for (path, rel) in files {
                    let name = Path::new(&rel).file_name().unwrap_or_default().to_string_lossy().into_owned();
                    // 同步任务按文件粒度汇报进度，字节级回调空置即可
                    let progress: Arc<dyn Fn(UploadProgress) + Send + Sync> = Arc::new(|_| {});
                    let ctx = UploadCtx {
                        resume: None,
                        progress,
                        checkpoint: Arc::new(|_| {}),
                        cancel: CancellationToken::new(),
                    };
                    match drive.upload(&parent_fid, &name, &path, ctx).await {
                        Ok(()) => counts.uploaded += 1,
                        Err(e) => {
                            counts.failed += 1;
                            self.emit(SyncProgress {
                                task_id: task.id.clone(),
                                task_name: task_name.to_owned(),
                                phase: "upload".into(),
                                message: format!("上传 {rel} 失败：{e}"),
                                counts: None,
                            });
                        }
                    }
                    done += 1;
                    self.emit(SyncProgress {
                        task_id: task.id.clone(),
                        task_name: task_name.to_owned(),
                        phase: "upload".into(),
                        message: format!("上传中 {done}/{total}：{rel}"),
                        counts: None,
                    });
                }
            }
        }

        // 下载：直链流式写盘（同步是文件粒度的事务，不进传输队列）
        for (file, rel) in downloads {
            let dest = local_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match stream_download(&download_http, drive.as_ref(), &file.fid, &dest).await {
                Ok(()) => counts.downloaded += 1,
                Err(e) => {
                    counts.failed += 1;
                    self.emit(SyncProgress {
                        task_id: task.id.clone(),
                        task_name: task_name.to_owned(),
                        phase: "download".into(),
                        message: format!("下载 {rel} 失败：{e}"),
                        counts: None,
                    });
                }
            }
            done += 1;
            self.emit(SyncProgress {
                task_id: task.id.clone(),
                task_name: task_name.to_owned(),
                phase: "download".into(),
                message: format!("下载中 {done}/{total}：{rel}"),
                counts: None,
            });
        }

        // 删除远端
        if !delete_remote.is_empty() {
            match drive.delete(&delete_remote).await {
                Ok(()) => counts.deleted_remote = delete_remote.len() as u32,
                Err(e) => {
                    counts.failed += 1;
                    self.emit(SyncProgress {
                        task_id: task.id.clone(),
                        task_name: task_name.to_owned(),
                        phase: "delete".into(),
                        message: format!("删除网盘文件失败：{e}"),
                        counts: None,
                    });
                }
            }
        }
        // 删除本地
        for path in delete_local {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => counts.deleted_local += 1,
                Err(e) => {
                    counts.failed += 1;
                    self.emit(SyncProgress {
                        task_id: task.id.clone(),
                        task_name: task_name.to_owned(),
                        phase: "delete".into(),
                        message: format!("删除本地 {} 失败：{e}", path.display()),
                        counts: None,
                    });
                }
            }
        }

        Ok(counts)
    }
}

/// running 标记的 RAII 守卫：run_inner 正常/异常返回都释放
struct RunGuard {
    manager: Arc<SyncManager>,
    id: String,
}

impl RunGuard {
    fn release(self) {
        let mut inner = self.manager.inner.lock().expect("sync lock");
        inner.running.remove(&self.id);
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut inner = self.manager.inner.lock().expect("sync lock");
        inner.running.remove(&self.id);
    }
}

/// 冲突副本名：`a/b/c.txt` → `a/b/c (冲突 2026-11-29).txt`
fn conflict_name(rel: &str) -> String {
    let date = chrono::Local::now().format("%Y-%m-%d");
    let path = Path::new(rel);
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let conflicted = match name.rfind('.') {
        Some(i) if i > 0 => format!("{} (冲突 {date}){}", &name[..i], &name[i..]),
        _ => format!("{name} (冲突 {date})"),
    };
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            format!("{}/{}", parent.to_string_lossy().replace('\\', "/"), conflicted)
        }
        _ => conflicted,
    }
}

/// 在网盘侧逐级建立 rel_dir（"a/b/c"），返回最终 fid；空串直接返回 root
async fn ensure_remote_dir(drive: &dyn Drive, root_fid: &str, rel_dir: &str) -> Result<String, AppError> {
    let mut fid = root_fid.to_owned();
    for part in rel_dir.split('/').filter(|s| !s.is_empty()) {
        fid = drive.ensure_folder(&fid, part).await?;
    }
    Ok(fid)
}

/// 递归扫描本地目录（阻塞 IO，放 spawn_blocking）
async fn scan_local(root: &Path) -> Result<BTreeMap<String, LocalFile>, AppError> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut out = BTreeMap::new();
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > MAX_DEPTH {
                return Err(AppError::Invalid(format!("本地目录嵌套超过 {MAX_DEPTH} 层：{}", dir.display())));
            }
            let entries = std::fs::read_dir(&dir)
                .map_err(|e| AppError::Invalid(format!("读不到本地目录 {}：{e}", dir.display())))?;
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else { continue };
                if meta.is_dir() {
                    // 跳过符号链接，防环
                    if !path.is_symlink() {
                        stack.push((path, depth + 1));
                    }
                    continue;
                }
                if out.len() >= MAX_ENTRIES {
                    return Err(AppError::Invalid(format!("本地文件超过 {MAX_ENTRIES} 个，超出同步能力上限")));
                }
                let rel = path.strip_prefix(&root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                out.insert(rel, LocalFile { size: meta.len(), mtime });
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| AppError::Internal(format!("本地扫描线程失败：{e}")))?
}

/// 递归扫描网盘目录（BFS，drive.list 逐层）
async fn scan_remote(
    drive: &dyn Drive,
    drive_id: &str,
    root_fid: &str,
) -> Result<BTreeMap<String, RemoteFile>, AppError> {
    let mut out = BTreeMap::new();
    let mut queue: std::collections::VecDeque<(String, String, usize)> = std::collections::VecDeque::new(); // (fid, rel, depth)
    queue.push_back((root_fid.to_owned(), String::new(), 0));
    while let Some((fid, rel, depth)) = queue.pop_front() {
        // 走跨工具共享的目录缓存（60s TTL）：与重复清理的扫描互惠
        let children = crate::aggregate::cached_tree_list(drive, drive_id, &fid).await?;
        for f in children {
            let child_rel = if rel.is_empty() { f.name.clone() } else { format!("{rel}/{}", f.name) };
            if f.is_dir {
                if depth + 1 > MAX_DEPTH {
                    return Err(AppError::Invalid(format!("网盘目录嵌套超过 {MAX_DEPTH} 层：{child_rel}")));
                }
                queue.push_back((f.fid.clone(), child_rel, depth + 1));
                continue;
            }
            if out.len() >= MAX_ENTRIES {
                return Err(AppError::Invalid(format!("网盘文件超过 {MAX_ENTRIES} 个，超出同步能力上限")));
            }
            let mtime = f
                .time
                .as_deref()
                .and_then(|t| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M").ok())
                .and_then(|t| t.and_local_timezone(chrono::Local).single())
                .map(|t| t.timestamp_millis())
                .unwrap_or(0);
            out.insert(child_rel, RemoteFile { fid: f.fid, size: f.size.unwrap_or(0), mtime });
        }
    }
    Ok(out)
}

/// 直链流式下载到本地文件（单连接；同步按文件粒度，不需要分段并发）
async fn stream_download(
    client: &reqwest::Client,
    drive: &dyn Drive,
    fid: &str,
    dest: &Path,
) -> Result<(), AppError> {
    let link = drive.download_link(fid).await?;
    let mut request = client.get(&link.url);
    for (name, value) in &link.headers {
        request = request.header(*name, value);
    }
    let mut response = request.send().await?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::Api(format!("下载失败（HTTP {status}）")));
    }
    let tmp = dest.with_extension("sync.part");
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| AppError::Internal(format!("创建 {} 失败：{e}", tmp.display())))?;
    while let Some(chunk) = response.chunk().await? {
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await.map_err(|e| {
            AppError::Internal(format!("写入 {} 失败：{e}", tmp.display()))
        })?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await.map_err(|e| AppError::Internal(e.to_string()))?;
    drop(file);
    // Windows rename 会覆盖目标
    tokio::fs::rename(&tmp, dest).await.map_err(|e| {
        AppError::Internal(format!("写入 {} 失败（文件可能被占用）：{e}", dest.display()))
    })?;
    Ok(())
}

// ---------- Tauri 命令 ----------

#[tauri::command]
pub fn sync_list(manager: tauri::State<'_, Arc<SyncManager>>) -> Vec<SyncTask> {
    manager.list()
}

#[tauri::command]
pub fn sync_save(manager: tauri::State<'_, Arc<SyncManager>>, task: SyncTask) -> Result<SyncTask> {
    manager.save(task)
}

#[tauri::command]
pub fn sync_remove(manager: tauri::State<'_, Arc<SyncManager>>, id: String) -> Result<()> {
    manager.remove(&id)
}

#[tauri::command]
pub fn sync_run_now(manager: tauri::State<'_, Arc<SyncManager>>, id: String) -> bool {
    manager.run_now(&id)
}
