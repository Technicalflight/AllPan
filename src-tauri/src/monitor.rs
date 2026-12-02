//! 账号健康监听：后台定时探活，登录态彻底失效的账号自动移除并通知前端撤出侧边栏。
//!
//! 只把 AppError::Auth（登录态错误）计入失效；网络失败 / 限频 / 接口错误一律不计，
//! 断网或风控不会误删好账号。百度「安全验证」类错误完成浏览器验证即可恢复，同样不计。
//! 连续两次 Auth 失败才移除：
//! - 后台路径：探活跨周期累计（10 分钟一轮，首败后 30 秒复核）；
//! - 快路径：用户操作报 auth 错后前端立即调 probe_account（操作失败算第一击，
//!   探活 + 3 秒复核补足），真失效几秒内就移除，不用等下一轮。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::accounts::DriveManager;
use crate::error::AppError;

pub const EVENT: &str = "account://removed";

/// 探活周期：失效账号最多再留一个周期
const PROBE_INTERVAL: Duration = Duration::from_secs(600);
/// 启动后先等 20 秒，避开启动时的一波加载请求
const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// 后台路径的复核间隔：真失效会连续失败，瞬时误报会自愈
const BACKGROUND_CONFIRM: Duration = Duration::from_secs(30);
/// 用户操作报错后的立即复核，别让用户等太久
pub const FAST_CONFIRM: Duration = Duration::from_secs(3);
/// 逐盘间隔：探活请求一个一个发，不和用户操作叠加触发风控
const PROBE_GAP: Duration = Duration::from_secs(3);
/// 移除需要累计的连续 Auth 失败次数
const STRIKES_TO_REMOVE: u32 = 2;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRemoved {
    pub drive_id: String,
    pub name: String,
    pub reason: String,
}

/// 一次探活的结论
enum Verdict {
    /// 登录态有效
    Alive,
    /// 登录态失效（可恢复的风控/验证类错误不算）
    Dead(String),
    /// 网络/凭据存储/接口错误：既不计入也不清零，等下一轮
    Inconclusive,
}

pub struct AccountMonitor {
    app: AppHandle,
    /// 累计的连续 Auth 失败次数与最近原因；成功探活即清零（自愈）
    strikes: Mutex<HashMap<String, (u32, String)>>,
}

impl AccountMonitor {
    pub fn new(app: AppHandle) -> Self {
        Self { app, strikes: Mutex::default() }
    }

    /// 启动后台探活循环
    pub fn start(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(STARTUP_DELAY).await;
            loop {
                me.probe_all().await;
                tokio::time::sleep(PROBE_INTERVAL).await;
            }
        });
    }

    async fn probe_all(&self) {
        let accounts = self.app.state::<DriveManager>().list();
        for account in accounts {
            tokio::time::sleep(PROBE_GAP).await;
            self.verify_and_maybe_remove(&account.id, &account.name, account.root_fid, BACKGROUND_CONFIRM)
                .await;
        }
    }

    /// 探活 + 复核 + 达标移除。返回是否移除了账号。
    pub async fn verify_and_maybe_remove(
        &self,
        drive_id: &str,
        name: &str,
        root_fid: &str,
        confirm_delay: Duration,
    ) -> bool {
        match self.probe(drive_id, root_fid).await {
            Verdict::Alive => {
                self.strikes.lock().expect("monitor lock").remove(drive_id);
                false
            }
            Verdict::Inconclusive => false,
            Verdict::Dead(reason) => {
                let mut count = {
                    let mut strikes = self.strikes.lock().expect("monitor lock");
                    let entry = strikes.entry(drive_id.to_owned()).or_insert((0, reason.clone()));
                    entry.0 += 1;
                    entry.1 = reason.clone();
                    entry.0
                };
                if count < STRIKES_TO_REMOVE {
                    // 首败复核：真失效会连续失败，瞬时误报自愈
                    tokio::time::sleep(confirm_delay).await;
                    match self.probe(drive_id, root_fid).await {
                        Verdict::Alive => {
                            self.strikes.lock().expect("monitor lock").remove(drive_id);
                            return false;
                        }
                        Verdict::Dead(confirm_reason) => {
                            let mut strikes = self.strikes.lock().expect("monitor lock");
                            if let Some(entry) = strikes.get_mut(drive_id) {
                                entry.0 += 1;
                                entry.1 = confirm_reason;
                                count = entry.0;
                            }
                        }
                        Verdict::Inconclusive => return false,
                    }
                }
                if count < STRIKES_TO_REMOVE {
                    return false;
                }
                // 锁内取完要用的值再放开：std 的 MutexGuard 不是 Send，不能跨 await 持有
                let reason = {
                    let strikes = self.strikes.lock().expect("monitor lock");
                    strikes.get(drive_id).map(|(_, r)| r.clone()).unwrap_or_default()
                };
                self.remove_and_notify(drive_id, name, &reason).await
            }
        }
    }

    async fn probe(&self, drive_id: &str, root_fid: &str) -> Verdict {
        let manager = self.app.state::<DriveManager>();
        let drive = match manager.drive(drive_id).await {
            Ok(drive) => drive,
            Err(AppError::Auth(e)) => return Verdict::Dead(e),
            // 已被并发移除 / 凭据存储故障 / 网络问题：说不清登录态，不计数
            Err(_) => return Verdict::Inconclusive,
        };
        match drive.list(root_fid).await {
            Ok(_) => Verdict::Alive,
            Err(AppError::Auth(e)) if !is_recoverable(&e) => Verdict::Dead(e),
            Err(_) => Verdict::Inconclusive,
        }
    }

    async fn remove_and_notify(&self, drive_id: &str, name: &str, reason: &str) -> bool {
        let manager = self.app.state::<DriveManager>();
        match manager.remove(drive_id) {
            Ok(()) => {
                self.strikes.lock().expect("monitor lock").remove(drive_id);
                eprintln!("[allpan] 账号「{name}」登录失效（{reason}），已自动移除");
                let _ = self.app.emit(
                    EVENT,
                    &AccountRemoved {
                        drive_id: drive_id.to_owned(),
                        name: name.to_owned(),
                        reason: reason.to_owned(),
                    },
                );
                true
            }
            // 已被用户手动移除等并发情况：不用报错
            Err(_) => false,
        }
    }
}

/// 可恢复的登录类错误不计入失效：百度风控（安全验证）在浏览器里完成验证即可解锁
fn is_recoverable(reason: &str) -> bool {
    reason.contains("安全验证")
}
