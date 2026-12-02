//! 网盘账号管理。账号元数据（不含凭据）存在应用数据目录的 accounts.json，
//! 凭据交给 secrets 模块；驱动实例按需登录并缓存，启动时不发网络请求。

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::drive::{self, Drive, DriveKind, Quota};
use crate::error::{AppError, Result};
use crate::secrets::{self, Credentials};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountMeta {
    id: String,
    kind: DriveKind,
    name: String,
    /// 上次查询到的容量，列表展示用
    #[serde(default)]
    quota: Quota,
}

/// 与前端 DriveAccount 对齐
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveAccount {
    pub id: String,
    pub kind: DriveKind,
    pub name: String,
    pub root_fid: &'static str,
    pub used: u64,
    pub total: u64,
}

impl From<&AccountMeta> for DriveAccount {
    fn from(meta: &AccountMeta) -> Self {
        Self {
            id: meta.id.clone(),
            kind: meta.kind,
            name: meta.name.clone(),
            root_fid: meta.kind.root_fid(),
            used: meta.quota.used,
            total: meta.quota.total,
        }
    }
}

/// 同一账号并发的首次访问只登录一次；登录失败时单元格保持为空，下次访问会重试
type DriveCell = Arc<OnceCell<Arc<dyn Drive>>>;

pub struct DriveManager {
    path: PathBuf,
    http: Client,
    accounts: Mutex<Vec<AccountMeta>>,
    drives: Mutex<HashMap<String, DriveCell>>,
}

impl DriveManager {
    pub fn load(data_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&data_dir)?;
        let path = data_dir.join("accounts.json");
        let accounts = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        // 请求卡住时报超时，而不是让前端一直停在加载状态
        // 共享客户端永远直连：国内网盘/OneDrive 不依赖代理，Clash 开关不影响它们；
        // 国际网盘驱动内部用自己的跟随代理客户端（net_proxy::SwitchingClient）
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            path,
            http,
            accounts: Mutex::new(accounts),
            drives: Mutex::default(),
        })
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub fn list(&self) -> Vec<DriveAccount> {
        self.accounts.lock().expect("accounts lock").iter().map(DriveAccount::from).collect()
    }

    pub async fn add(&self, kind: DriveKind, name: &str, credentials: Credentials) -> Result<DriveAccount> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::Invalid("请填写网盘名称".into()));
        }
        if self.accounts.lock().expect("accounts lock").iter().any(|a| a.name == name) {
            return Err(AppError::Invalid("已存在同名网盘".into()));
        }

        let id = format!("{}-{}", kind.as_str(), &Uuid::new_v4().simple().to_string()[..8]);
        secrets::save(&id, &credentials)?;
        let drive = match drive::connect(self.http.clone(), kind, id.clone(), credentials).await {
            Ok(drive) => drive,
            Err(e) => {
                let _ = secrets::delete(&id);
                return Err(e);
            }
        };
        // 容量查询失败不影响添加，之后可以再刷新
        let quota = drive.quota().await.unwrap_or_default();
        let meta = AccountMeta { id: id.clone(), kind, name: name.to_owned(), quota };

        {
            let mut accounts = self.accounts.lock().expect("accounts lock");
            // 查重发生在两个 await 之前：并发添加同名网盘（双击/重试）会双双通过
            // 第一道检查，这里必须复查，否则账号列表出现重名
            if accounts.iter().any(|a| a.name == name) {
                let _ = secrets::delete(&id);
                return Err(AppError::Invalid("已存在同名网盘".into()));
            }
            let mut next = accounts.clone();
            next.push(meta.clone());
            if let Err(e) = self.persist(&next) {
                let _ = secrets::delete(&id);
                return Err(e);
            }
            *accounts = next;
        }
        let cell = OnceCell::new_with(Some(drive));
        self.drives.lock().expect("drives lock").insert(id, Arc::new(cell));
        Ok(DriveAccount::from(&meta))
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        {
            let mut accounts = self.accounts.lock().expect("accounts lock");
            let next: Vec<_> = accounts.iter().filter(|a| a.id != id).cloned().collect();
            if next.len() == accounts.len() {
                return Err(AppError::DriveNotFound(id.to_owned()));
            }
            self.persist(&next)?;
            *accounts = next;
        }
        self.drives.lock().expect("drives lock").remove(id);
        // 百度安全验证未完成的挑战和验证会话一并清掉
        crate::baidu_verify::drop_account(id);
        // 账号已经从列表删掉了，这里再报错前端就不会移除它，侧边栏会留一个点不开的网盘。
        // 残留的凭据只占一点空间，记日志即可
        if let Err(e) = secrets::delete(id) {
            eprintln!("[allpan] 删除网盘 {id} 的凭据失败：{e}");
        }
        Ok(())
    }

    pub async fn refresh_quota(&self, id: &str) -> Result<DriveAccount> {
        let quota = self.drive(id).await?.quota().await?;
        let mut accounts = self.accounts.lock().expect("accounts lock");
        let mut next = accounts.clone();
        let meta = next
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| AppError::DriveNotFound(id.to_owned()))?;
        meta.quota = quota;
        let account = DriveAccount::from(&*meta);
        self.persist(&next)?;
        *accounts = next;
        Ok(account)
    }

    pub async fn drive(&self, id: &str) -> Result<Arc<dyn Drive>> {
        let kind = self
            .accounts
            .lock()
            .expect("accounts lock")
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.kind)
            .ok_or_else(|| AppError::DriveNotFound(id.to_owned()))?;
        let cell = self.drives.lock().expect("drives lock").entry(id.to_owned()).or_default().clone();
        let drive = cell
            .get_or_try_init(|| async {
                let credentials = secrets::load(id)?;
                drive::connect(self.http.clone(), kind, id.to_owned(), credentials).await
            })
            .await?;
        Ok(drive.clone())
    }

    /// 先写临时文件再替换，避免写到一半崩溃导致账号列表损坏
    fn persist(&self, accounts: &[AccountMeta]) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(accounts)?)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}
