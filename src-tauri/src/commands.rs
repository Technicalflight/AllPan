//! 暴露给前端的命令。参数名在 JS 侧是 camelCase（driveId、parentFid），
//! 失败时前端收到 `{ code, message }`，见 error.rs。

use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::accounts::{DriveAccount, DriveManager};
use crate::drive::alipan_qr::{self, QrSession, QrStatus};
use crate::drive::web_qr::{self, Session as WebQrSession};
use crate::drive::sms_login;
use crate::drive::{DriveFile, DriveKind, OpenedShare, ShareLink, ShareOptions};
use crate::oauth_login;
use crate::share_link::{self, ParsedShare};
use crate::error::{AppError, Result};
use crate::preview::{Preview, TextPreview};
use crate::secrets::Credentials;
use crate::site_icon::SiteIcons;
use crate::transfer::{DownloadItem, TransferManager, TransferTask};

type Transfers<'a> = State<'a, Arc<TransferManager>>;

/// 扫码状态；确认后账号已经添加好，直接返回给前端
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum QrPoll {
    Waiting,
    Scanned,
    Expired,
    Canceled,
    Confirmed { drive: DriveAccount },
}

/// 失败的命令打印到 `pnpm tauri dev` 的终端，方便排查网盘接口问题
fn logged<T>(command: &str, result: Result<T>) -> Result<T> {
    if let Err(e) = &result {
        // 上游错误原文可能几千字符，截断避免刷爆终端/日志
        let message = e.to_string().chars().take(1500).collect::<String>();
        eprintln!("[allpan] {command} 失败：{message}");
    }
    result
}

fn file_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::Invalid("名称不能为空".into()));
    }
    if name.contains(['/', '\\']) {
        return Err(AppError::Invalid("名称不能包含 / 或 \\".into()));
    }
    // 网盘侧的名称上限普遍 ≤255，提前拦下超长串（也防它被打进错误日志）
    if name.chars().count() > 255 {
        return Err(AppError::Invalid("名称过长（最多 255 字符）".into()));
    }
    Ok(name)
}

#[tauri::command]
pub fn list_drives(manager: State<'_, DriveManager>) -> Vec<DriveAccount> {
    manager.list()
}

#[tauri::command]
pub async fn add_drive(
    manager: State<'_, DriveManager>,
    kind: DriveKind,
    name: String,
    credentials: Credentials,
) -> Result<DriveAccount> {
    manager.add(kind, &name, credentials).await
}

#[tauri::command]
pub async fn alipan_qr_start(manager: State<'_, DriveManager>) -> Result<QrSession> {
    alipan_qr::start(manager.http()).await
}

#[tauri::command]
pub async fn alipan_qr_poll(
    manager: State<'_, DriveManager>,
    t: u64,
    ck: String,
    name: String,
) -> Result<QrPoll> {
    Ok(match alipan_qr::poll(manager.http(), t, &ck).await? {
        QrStatus::Waiting => QrPoll::Waiting,
        QrStatus::Scanned => QrPoll::Scanned,
        QrStatus::Expired => QrPoll::Expired,
        QrStatus::Canceled => QrPoll::Canceled,
        QrStatus::Confirmed(refresh_token) => {
            let credentials = Credentials::from([("refreshToken".to_owned(), refresh_token)]);
            QrPoll::Confirmed { drive: manager.add(DriveKind::Alipan, &name, credentials).await? }
        }
    })
}

/// 115 / 百度 / 夸克的扫码登录：生成二维码（会话状态原样回传给 poll）
#[tauri::command]
pub async fn qr_start(manager: State<'_, DriveManager>, kind: DriveKind) -> Result<WebQrSession> {
    logged("qr_start", web_qr::start(manager.http(), kind).await)
}

/// 轮询扫码状态；确认后用换到的 Cookie 直接添加账号
#[tauri::command]
pub async fn qr_poll(
    manager: State<'_, DriveManager>,
    kind: DriveKind,
    state: serde_json::Value,
    name: String,
) -> Result<QrPoll> {
    logged("qr_poll", async {
        Ok(match web_qr::poll(manager.http(), kind, &state).await? {
            web_qr::Outcome::Waiting => QrPoll::Waiting,
            web_qr::Outcome::Scanned => QrPoll::Scanned,
            web_qr::Outcome::Expired => QrPoll::Expired,
            web_qr::Outcome::Canceled => QrPoll::Canceled,
            web_qr::Outcome::Confirmed(credentials) => {
                let credentials: Credentials = serde_json::from_value(credentials)
                    .map_err(|e| AppError::Internal(format!("扫码凭据格式异常（{e}）")))?;
                QrPoll::Confirmed { drive: manager.add(kind, &name, credentials).await? }
            }
        })
    }
    .await)
}

/// OAuth 登录第一步：打开系统浏览器的授权页，并启动本地回环回调服务
#[tauri::command]
pub async fn oauth_start(
    kind: DriveKind,
    // BaiduOpen 等需要用户自有应用凭据的网盘：随授权页一起带上
    extra: Option<Credentials>,
) -> Result<serde_json::Value> {
    logged("oauth_start", oauth_login::start(kind, extra.as_ref()).await)
}

/// OAuth 登录轮询：用户在浏览器完成授权后拿到凭据并直接添加账号
#[tauri::command]
pub async fn oauth_poll(
    manager: State<'_, DriveManager>,
    kind: DriveKind,
    name: String,
) -> Result<QrPoll> {
    logged("oauth_poll", async {
        Ok(match oauth_login::poll(kind)? {
            oauth_login::Outcome::Waiting => QrPoll::Waiting,
            oauth_login::Outcome::Confirmed(credentials) => {
                let credentials: Credentials = serde_json::from_value(credentials)
                    .map_err(|e| AppError::Internal(format!("OAuth 凭据格式异常（{e}）")))?;
                QrPoll::Confirmed { drive: manager.add(kind, &name, credentials).await? }
            }
        })
    }
    .await)
}

/// 短信验证码登录第一步：发验证码，返回的会话在确认时原样传回
#[tauri::command]
pub async fn sms_send(
    manager: State<'_, DriveManager>,
    kind: DriveKind,
    mobile: String,
    // 123 云盘的发码要求阿里云验证码凭据（前端渲染官方验证码组件后回传）
    captcha: Option<String>,
) -> Result<serde_json::Value> {
    logged(
        "sms_send",
        sms_login::send(manager.http(), kind, &mobile, captcha.as_deref().unwrap_or_default()).await,
    )
}

/// 短信验证码登录第二步：验证码确认后直接添加账号
#[tauri::command]
pub async fn sms_verify(
    manager: State<'_, DriveManager>,
    kind: DriveKind,
    state: serde_json::Value,
    code: String,
    name: String,
) -> Result<QrPoll> {
    logged("sms_verify", async {
        let credentials = sms_login::verify(manager.http(), kind, &state, &code).await?;
        Ok(QrPoll::Confirmed { drive: manager.add(kind, &name, credentials).await? })
    }
    .await)
}

#[tauri::command]
pub fn remove_drive(manager: State<'_, DriveManager>, drive_id: String) -> Result<()> {
    manager.remove(&drive_id)
}

/// 账号健康探活（见 monitor.rs）：连续两次登录态失败会自动移除并广播事件。
/// 用户操作报 auth 错后前端立即调这个（操作失败算第一击），真失效几秒内撤出侧边栏
#[tauri::command]
pub async fn probe_account(
    manager: State<'_, DriveManager>,
    monitor: State<'_, Arc<crate::monitor::AccountMonitor>>,
    drive_id: String,
) -> Result<bool> {
    let Some(account) = manager.list().into_iter().find(|a| a.id == drive_id) else {
        return Ok(false);
    };
    Ok(
        monitor
            .verify_and_maybe_remove(&account.id, &account.name, account.root_fid, crate::monitor::FAST_CONFIRM)
            .await,
    )
}

/// 剪贴板分享识别开关（见 clipboard_watch.rs）
#[tauri::command]
pub fn set_clipboard_watch(enabled: bool) {
    crate::clipboard_watch::set_enabled(enabled);
}

#[tauri::command]
pub async fn refresh_quota(manager: State<'_, DriveManager>, drive_id: String) -> Result<DriveAccount> {
    logged("refresh_quota", manager.refresh_quota(&drive_id).await)
}

/// 百度安全验证：读取待完成挑战的绑定手机（passport getapi），没有待完成挑战时报错
#[tauri::command]
pub async fn baidu_verify_sms_info(manager: State<'_, DriveManager>, drive_id: String) -> Result<String> {
    logged("baidu_verify_sms_info", crate::baidu_verify::sms_info(manager.http(), &drive_id).await)
}

/// 百度安全验证：向绑定手机发送短信验证码（passport send）
#[tauri::command]
pub async fn baidu_verify_sms_send(manager: State<'_, DriveManager>, drive_id: String) -> Result<()> {
    logged("baidu_verify_sms_send", crate::baidu_verify::sms_send(manager.http(), &drive_id).await)
}

/// 百度安全验证：校验用户输入的短信验证码（passport check），通过后重试原操作即可放行
#[tauri::command]
pub async fn baidu_verify_sms_check(
    manager: State<'_, DriveManager>,
    drive_id: String,
    code: String,
) -> Result<()> {
    logged(
        "baidu_verify_sms_check",
        crate::baidu_verify::sms_check(manager.http(), &drive_id, &code).await,
    )
}

#[tauri::command]
pub async fn list_files(manager: State<'_, DriveManager>, drive_id: String, fid: String) -> Result<Vec<DriveFile>> {
    let result = async { manager.drive(&drive_id).await?.list(&fid).await }.await;
    logged("list_files", result)
}

/// 按文件名搜索整个网盘；不支持的网盘返回 Unsupported，前端退回到当前目录过滤
#[tauri::command]
pub async fn search_files(manager: State<'_, DriveManager>, drive_id: String, keyword: String) -> Result<Vec<DriveFile>> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(Vec::new());
    }
    let result = async { manager.drive(&drive_id).await?.search(keyword).await }.await;
    logged("search_files", result)
}

#[tauri::command]
pub async fn create_folder(
    manager: State<'_, DriveManager>,
    drive_id: String,
    parent_fid: String,
    name: String,
) -> Result<DriveFile> {
    let name = file_name(&name)?;
    manager.drive(&drive_id).await?.create_folder(&parent_fid, name).await
}

#[tauri::command]
pub async fn rename_file(manager: State<'_, DriveManager>, drive_id: String, fid: String, name: String) -> Result<()> {
    let name = file_name(&name)?;
    let result = async { manager.drive(&drive_id).await?.rename(&fid, name).await }.await;
    if result.is_ok() {
        crate::aggregate::invalidate_dup_trees(&drive_id);
    }
    logged("rename_file", result)
}

#[tauri::command]
pub async fn delete_files(manager: State<'_, DriveManager>, drive_id: String, fids: Vec<String>) -> Result<()> {
    let result = async { manager.drive(&drive_id).await?.delete(&fids).await }.await;
    if result.is_ok() {
        crate::aggregate::invalidate_dup_trees(&drive_id);
    }
    logged("delete_files", result)
}

/// 提取码为空视为不设；否则必须是 4 位字母或数字
pub(crate) fn share_options(options: ShareOptions) -> Result<ShareOptions> {
    if options.expire_days == Some(0) {
        return Err(AppError::Invalid("有效期至少 1 天".into()));
    }
    let password = options.password.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    if let Some(p) = &password
        && !(p.len() == 4 && p.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return Err(AppError::Invalid("提取码须为 4 位字母或数字".into()));
    }
    Ok(ShareOptions { expire_days: options.expire_days, password })
}

#[tauri::command]
pub async fn share_files(
    manager: State<'_, DriveManager>,
    drive_id: String,
    fids: Vec<String>,
    options: ShareOptions,
) -> Result<ShareLink> {
    let options = share_options(options)?;
    let result = async { manager.drive(&drive_id).await?.share(&fids, &options).await }.await;
    logged("share_files", result)
}

#[tauri::command]
pub async fn move_files(
    manager: State<'_, DriveManager>,
    drive_id: String,
    fids: Vec<String>,
    target_fid: String,
) -> Result<()> {
    let result = async { manager.drive(&drive_id).await?.move_files(&fids, &target_fid).await }.await;
    if result.is_ok() {
        crate::aggregate::invalidate_dup_trees(&drive_id);
    }
    logged("move_files", result)
}

#[tauri::command]
pub async fn copy_files(
    manager: State<'_, DriveManager>,
    drive_id: String,
    fids: Vec<String>,
    target_fid: String,
) -> Result<()> {
    let result = async { manager.drive(&drive_id).await?.copy_files(&fids, &target_fid).await }.await;
    if result.is_ok() {
        crate::aggregate::invalidate_dup_trees(&drive_id);
    }
    logged("copy_files", result)
}

#[tauri::command]
pub async fn list_trash(manager: State<'_, DriveManager>, drive_id: String) -> Result<Vec<DriveFile>> {
    logged("list_trash", async { manager.drive(&drive_id).await?.list_trash().await }.await)
}

#[tauri::command]
pub async fn restore_files(manager: State<'_, DriveManager>, drive_id: String, fids: Vec<String>) -> Result<()> {
    crate::aggregate::invalidate_trash_cache(&drive_id);
    crate::aggregate::invalidate_dup_trees(&drive_id);
    logged("restore_files", async { manager.drive(&drive_id).await?.restore(&fids).await }.await)
}

#[tauri::command]
pub async fn delete_forever(manager: State<'_, DriveManager>, drive_id: String, fids: Vec<String>) -> Result<()> {
    crate::aggregate::invalidate_trash_cache(&drive_id);
    crate::aggregate::invalidate_dup_trees(&drive_id);
    logged("delete_forever", async { manager.drive(&drive_id).await?.delete_forever(&fids).await }.await)
}

#[tauri::command]
pub async fn empty_trash(manager: State<'_, DriveManager>, drive_id: String) -> Result<()> {
    crate::aggregate::invalidate_trash_cache(&drive_id);
    crate::aggregate::invalidate_dup_trees(&drive_id);
    logged("empty_trash", async { manager.drive(&drive_id).await?.empty_trash().await }.await)
}

/// 识别粘贴的文本里的分享链接和提取码；识别不出时返回 null
#[tauri::command]
pub fn parse_share_link(text: String) -> Option<ParsedShare> {
    share_link::parse(&text)
}

/// 用 drive_id 对应的账号打开别人的分享
#[tauri::command]
pub async fn open_share(
    manager: State<'_, DriveManager>,
    drive_id: String,
    share_id: String,
    password: Option<String>,
) -> Result<OpenedShare> {
    let share_id = share_id.trim();
    // 移动云盘口令带前缀，口令本身可以是汉字；经典蓝奏云是 "classic:{主机}/{短码}"
    let (id, extra): (&str, fn(char) -> bool) = if let Some(kouling) = share_id.strip_prefix(crate::share_link::C139_KOULING) {
        (kouling, char::is_alphanumeric)
    } else if let Some(classic) = share_id.strip_prefix(crate::share_link::LANZOU_CLASSIC) {
        (classic, |c| c == '.' || c == '/')
    } else {
        (share_id, |_| false)
    };
    let valid_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || extra(c);
    if id.is_empty() || !id.chars().all(valid_char) {
        return Err(AppError::Invalid("分享链接无效".into()));
    }
    let password = password.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    let result = async { manager.drive(&drive_id).await?.open_share(share_id, password.as_deref()).await }.await;
    logged("open_share", result)
}

#[tauri::command]
pub async fn list_share(
    manager: State<'_, DriveManager>,
    drive_id: String,
    session: String,
    dir: String,
) -> Result<Vec<DriveFile>> {
    let result = async { manager.drive(&drive_id).await?.list_share(&session, &dir).await }.await;
    logged("list_share", result)
}

#[tauri::command]
pub async fn save_share(
    manager: State<'_, DriveManager>,
    drive_id: String,
    session: String,
    fids: Vec<String>,
    target_fid: String,
) -> Result<()> {
    let result = async { manager.drive(&drive_id).await?.save_share(&session, &fids, &target_fid).await }.await;
    logged("save_share", result)
}

/// 文本文件的开头部分，用于预览
#[tauri::command]
pub async fn preview_text(
    preview: State<'_, Preview>,
    manager: State<'_, DriveManager>,
    drive_id: String,
    fid: String,
) -> Result<TextPreview> {
    logged("preview_text", preview.text(&manager, &drive_id, &fid).await)
}

#[tauri::command]
pub fn list_transfers(transfers: Transfers<'_>) -> Vec<TransferTask> {
    transfers.list()
}

/// 设置传输事件推送地址（webhook）；空串关闭
#[tauri::command]
pub fn set_webhook(transfers: Transfers<'_>, url: String) {
    transfers.set_webhook(url);
}

/// dir 为空时保存到系统下载目录
#[tauri::command]
pub async fn start_download(
    transfers: Transfers<'_>,
    drive_id: String,
    files: Vec<DownloadItem>,
    dir: Option<String>,
    share: Option<String>,
) -> Result<Vec<TransferTask>> {
    logged("start_download", transfers.add_downloads(&drive_id, files, dir, share).await)
}

/// paths 是本地文件或文件夹的绝对路径
#[tauri::command]
pub async fn start_upload(
    transfers: Transfers<'_>,
    drive_id: String,
    parent_fid: String,
    paths: Vec<String>,
) -> Result<Vec<TransferTask>> {
    let result = transfers.add_uploads(&drive_id, &parent_fid, paths).await;
    // 上传会把新文件写进网盘：让重复清理的树缓存失效（转存也是删除副作用，走 restore 例外）
    if result.is_ok() {
        crate::aggregate::invalidate_dup_trees(&drive_id);
    }
    logged("start_upload", result)
}

/// 跨盘转存：A 盘的文件/文件夹复制到 B 盘。走「下载到本地暂存 → 上传」中继，
/// 任务进传输列表（进度/暂停/重试）；支持秒传的网盘在上传段自动零流量直传
#[tauri::command]
pub async fn start_cross_transfer(
    transfers: Transfers<'_>,
    source_drive_id: String,
    target_drive_id: String,
    target_parent_fid: String,
    files: Vec<DownloadItem>,
) -> Result<Vec<TransferTask>> {
    let result = transfers
        .add_cross_transfers(&source_drive_id, &target_drive_id, &target_parent_fid, files)
        .await;
    // 目标盘的目录树会变（先建结构再传文件）：树缓存提前失效
    if result.is_ok() {
        crate::aggregate::invalidate_dup_trees(&target_drive_id);
    }
    logged("start_cross_transfer", result)
}

#[tauri::command]
pub fn toggle_transfer(transfers: Transfers<'_>, id: String) -> Result<()> {
    transfers.toggle(&id)
}

#[tauri::command]
pub fn pause_all(transfers: Transfers<'_>) {
    transfers.pause_all();
}

#[tauri::command]
pub fn resume_all(transfers: Transfers<'_>) {
    transfers.resume_all();
}

#[tauri::command]
pub async fn remove_transfer(transfers: Transfers<'_>, id: String) -> Result<()> {
    transfers.remove(&id).await
}

#[tauri::command]
pub fn clear_done(transfers: Transfers<'_>) {
    transfers.clear_done();
}

/// 用系统默认程序打开下载完成的文件。路径由后端按任务 id 查，前端给不了任意路径
#[tauri::command]
pub fn open_transfer_file(app: tauri::AppHandle, transfers: Transfers<'_>, id: String) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    let path = transfers.done_path(&id)?;
    if !path.exists() {
        return Err(AppError::Invalid("文件已被移动或删除".into()));
    }
    app.opener()
        .open_path(path.to_string_lossy(), None::<&str>)
        .map_err(|e| AppError::Internal(format!("无法打开文件：{e}")))
}

#[tauri::command]
pub fn set_max_concurrent(transfers: Transfers<'_>, n: usize) {
    transfers.set_max_concurrent(n);
}

#[tauri::command]
pub fn set_connections(transfers: Transfers<'_>, n: usize) {
    transfers.set_connections(n);
}

/// 单位 KB/s，0 表示不限速
#[tauri::command]
pub fn set_speed_limit(transfers: Transfers<'_>, kb: u64) {
    transfers.set_speed_limit(kb);
}

/// 限速时段：时段内用 kb 限速，时段外用基础限速
#[tauri::command]
pub fn set_speed_window(
    transfers: Transfers<'_>,
    enabled: bool,
    start: String,
    end: String,
    kb: u64,
) {
    transfers.set_speed_window(enabled, start, end, kb);
}

/// 弹一条系统通知。前端决定什么时候发（设置开关、窗口是否在前台），这里只负责显示
#[tauri::command]
pub fn notify(app: tauri::AppHandle, title: String, body: String) -> Result<()> {
    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| AppError::Internal(format!("系统通知发送失败：{e}")))
}

/// 网盘官网图标（data URL），首次从官网获取后缓存在本地
#[tauri::command]
pub async fn drive_icon(icons: State<'_, SiteIcons>, kind: DriveKind) -> Result<String> {
    logged("drive_icon", icons.get(kind).await)
}
