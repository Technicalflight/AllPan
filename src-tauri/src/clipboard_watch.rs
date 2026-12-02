//! 剪贴板分享识别：周期读取剪贴板文本，命中网盘链接/口令时广播事件，
//! 前端弹「去转存」引导。只解析和转发命中的文本——其余复制内容（密码等）
//! 读完即弃，不进日志也不进事件流。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::share_link;

pub const EVENT: &str = "clipboard://share";
/// 轮询间隔：识别要跟手，但别让剪贴板一直被占用
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// 超长的文本（整篇文章之类）不是分享链接，跳过解析也省 CPU
const MAX_TEXT_LEN: usize = 2000;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardShare {
    /// 网盘名（夸克网盘 / 百度网盘 …），toast 用
    pub label: String,
    /// 命中的原文（可能带提取码），预填到转存输入框
    pub text: String,
}

static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        // 只对「新出现」的文本反应：同一份链接反复读时不重复打扰
        let last = Mutex::new(String::new());
        loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            if !ENABLED.load(Ordering::Relaxed) {
                continue;
            }
            // arboard 是同步 API，放进 blocking 线程；剪贴板被别的程序占用时读到空，跳过本轮
            let text = tokio::task::spawn_blocking(|| {
                arboard::Clipboard::new().and_then(|mut c| c.get_text()).map_err(|_| std::io::Error::other("clipboard"))
            })
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
            if text.is_empty() || text.len() > MAX_TEXT_LEN {
                continue;
            }
            {
                let mut guard = last.lock().expect("clipboard watch lock");
                if *guard == text {
                    continue;
                }
                *guard = text.clone();
            }
            if let Some(parsed) = share_link::parse(&text) {
                let _ = app.emit(EVENT, &ClipboardShare { label: parsed.kind.label().to_owned(), text });
            }
        }
    });
}
