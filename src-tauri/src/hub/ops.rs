//! 集中盘的文件操作：把 /网盘名/子路径 解析到具体网盘和 fid，再调网盘接口。
//! REST 和 WebDAV 共用这里。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tauri::Manager;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    disposition, file_item, file_name, mime_for, mount_item, normalize, segments, split_parent, Dir, Hub, HubError,
    HubResult, Item, Mount, Node, Op, Strategy,
};
use crate::accounts::DriveManager;
use crate::drive::{DriveFile, ShareLink, ShareOptions, UploadCtx, UploadProgress};
use crate::error::AppError;

impl Hub {
    pub(super) async fn resolve(&self, path: &str) -> HubResult<Node> {
        let segs = segments(path)?;
        let Some((first, rest)) = segs.split_first() else {
            return Ok(Node::Root);
        };
        let mount = self.mounts().into_iter().find(|m| &m.name == first).ok_or_else(|| HubError::not_found(path))?;
        if rest.is_empty() {
            return Ok(Node::Mount(mount));
        }
        let mut fid = mount.root_fid.clone();
        for (i, name) in rest.iter().enumerate() {
            let child = self.find_child(&mount, &fid, name).await?.ok_or_else(|| HubError::not_found(path))?;
            if i + 1 == rest.len() {
                return Ok(Node::Entry { mount, parent_fid: fid, file: child });
            }
            if !child.is_dir {
                break;
            }
            fid = child.fid;
        }
        Err(HubError::not_found(path))
    }

    pub(super) async fn resolve_dir(&self, path: &str) -> HubResult<Dir> {
        match self.resolve(path).await? {
            Node::Root => Ok(Dir::Root),
            Node::Mount(mount) => {
                let fid = mount.root_fid.clone();
                Ok(Dir::In { mount, fid })
            }
            Node::Entry { mount, file, .. } if file.is_dir => Ok(Dir::In { mount, fid: file.fid }),
            Node::Entry { .. } => Err(HubError::bad(format!("{path} 不是文件夹"))),
        }
    }

    pub(super) async fn list_dir(&self, path: &str) -> HubResult<Vec<Item>> {
        let base = normalize(path)?;
        match self.resolve_dir(path).await? {
            Dir::Root => Ok(self.mounts().iter().map(mount_item).collect()),
            Dir::In { mount, fid } => {
                Ok(self.children(&mount, &fid).await?.iter().map(|f| file_item(&base, &mount, f)).collect())
            }
        }
    }

    pub(super) async fn stat(&self, path: &str) -> HubResult<Item> {
        Ok(match self.resolve(path).await? {
            Node::Root => Item {
                name: String::new(),
                path: "/".into(),
                is_dir: true,
                size: None,
                modified: None,
                drive: None,
            },
            Node::Mount(mount) => mount_item(&mount),
            Node::Entry { mount, file, .. } => file_item(&split_parent(path)?.0, &mount, &file),
        })
    }

    /// 返回新建（或 exist_ok 时已有）的文件夹，以及是不是真的新建了
    pub(super) async fn mkdir(&self, path: &str, exist_ok: bool) -> HubResult<(Item, bool)> {
        let (parent, name) = split_parent(path)?;
        let name = file_name(&name)?;
        let Dir::In { mount, fid } = self.resolve_dir(&parent).await? else {
            return Err(HubError::forbidden("根目录下只有网盘文件夹，不能新建"));
        };
        if let Some(existing) = self.find_child(&mount, &fid, name).await? {
            if existing.is_dir && exist_ok {
                return Ok((file_item(&parent, &mount, &existing), false));
            }
            return Err(HubError::conflict("已存在同名文件或文件夹"));
        }
        let folder = self.drive(&mount.drive_id).await?.create_folder(&fid, name).await?;
        self.invalidate(&mount.drive_id);
        Ok((file_item(&parent, &mount, &folder), true))
    }

    pub(super) async fn rename(&self, path: &str, new_name: &str) -> HubResult<()> {
        let Node::Entry { mount, parent_fid, file } = self.resolve(path).await? else {
            return Err(HubError::forbidden("网盘文件夹的名称请在集中盘的成员设置里改"));
        };
        let name = file_name(new_name)?;
        if name == file.name {
            return Ok(());
        }
        if self.find_child(&mount, &parent_fid, name).await?.is_some() {
            return Err(HubError::conflict("已存在同名文件或文件夹"));
        }
        let result = self.drive(&mount.drive_id).await?.rename(&file.fid, name).await;
        self.invalidate(&mount.drive_id);
        Ok(result?)
    }

    /// 删除进网盘自己的回收站；按网盘分组，每个网盘一次请求
    pub(super) async fn delete(&self, paths: &[String]) -> HubResult<()> {
        let mut groups: Vec<(Mount, Vec<String>)> = Vec::new();
        for path in paths {
            let Node::Entry { mount, file, .. } = self.resolve(path).await? else {
                return Err(HubError::forbidden("不能删除根目录或网盘文件夹"));
            };
            match groups.iter_mut().find(|(m, _)| m.drive_id == mount.drive_id) {
                Some((_, fids)) => fids.push(file.fid),
                None => groups.push((mount, vec![file.fid])),
            }
        }
        for (mount, fids) in groups {
            let result = self.drive(&mount.drive_id).await?.delete(&fids).await;
            self.invalidate(&mount.drive_id);
            result?;
        }
        Ok(())
    }

    /// 批量移动 / 复制到同一网盘的另一个文件夹，名字不变
    pub(super) async fn transfer(&self, op: Op, paths: &[String], dst: &str) -> HubResult<()> {
        let Dir::In { mount: target, fid: target_fid } = self.resolve_dir(dst).await? else {
            return Err(HubError::forbidden("不能移动或复制到根目录"));
        };
        let mut fids = Vec::new();
        for path in paths {
            let Node::Entry { mount, file, .. } = self.resolve(path).await? else {
                return Err(HubError::forbidden("不能移动或复制根目录、网盘文件夹"));
            };
            if mount.drive_id != target.drive_id {
                return Err(HubError::bad("不支持跨网盘移动或复制"));
            }
            if self.find_child(&target, &target_fid, &file.name).await?.is_some() {
                return Err(HubError::conflict(format!("目标文件夹里已有「{}」", file.name)));
            }
            fids.push(file.fid);
        }
        if fids.is_empty() {
            return Ok(());
        }
        let drive = self.drive(&target.drive_id).await?;
        let result = match op {
            Op::Move => drive.move_files(&fids, &target_fid).await,
            Op::Copy => drive.copy_files(&fids, &target_fid).await,
        };
        self.invalidate(&target.drive_id);
        Ok(result?)
    }

    /// WebDAV 的 MOVE / COPY：目标是完整路径，可以顺带改名。返回目标原来是否存在
    pub(super) async fn relocate(&self, src: &str, dst: &str, op: Op, overwrite: bool) -> HubResult<bool> {
        let (src_parent, _) = split_parent(src)?;
        let (dst_parent, dst_name) = split_parent(dst)?;
        let dst_name = file_name(&dst_name)?.to_owned();
        if normalize(src)? == normalize(dst)? {
            return Err(HubError::forbidden("源和目标相同"));
        }
        let Node::Entry { mount, file, .. } = self.resolve(src).await? else {
            return Err(HubError::forbidden("不能移动或复制根目录、网盘文件夹"));
        };
        let Dir::In { mount: target, fid: target_fid } = self.resolve_dir(&dst_parent).await? else {
            return Err(HubError::forbidden("不能放到根目录"));
        };
        if target.drive_id != mount.drive_id {
            return Err(HubError::bad("不支持跨网盘移动或复制"));
        }
        let same_parent = normalize(&src_parent)? == normalize(&dst_parent)?;
        if same_parent && op == Op::Copy {
            return Err(HubError::new(StatusCode::NOT_IMPLEMENTED, "不支持在同一个文件夹里复制"));
        }
        let drive = self.drive(&mount.drive_id).await?;
        let mut existed = false;
        if let Some(existing) = self.find_child(&target, &target_fid, &dst_name).await? {
            if !overwrite {
                return Err(HubError::new(StatusCode::PRECONDITION_FAILED, "目标已存在"));
            }
            let result = drive.delete(&[existing.fid]).await;
            self.invalidate(&mount.drive_id);
            result?;
            existed = true;
        }
        if same_parent {
            let result = drive.rename(&file.fid, &dst_name).await;
            self.invalidate(&mount.drive_id);
            result?;
            return Ok(existed);
        }
        // 先按原名放过去再改名；目标里已有原名的东西就分不清了
        if dst_name != file.name && self.find_child(&target, &target_fid, &file.name).await?.is_some() {
            return Err(HubError::conflict("目标文件夹里已有同名文件，无法先移动再改名"));
        }
        let result = match op {
            Op::Move => drive.move_files(std::slice::from_ref(&file.fid), &target_fid).await,
            Op::Copy => drive.copy_files(std::slice::from_ref(&file.fid), &target_fid).await,
        };
        self.invalidate(&mount.drive_id);
        result?;
        if dst_name != file.name {
            let placed = self
                .find_child(&target, &target_fid, &file.name)
                .await?
                .ok_or_else(|| HubError::new(StatusCode::BAD_GATEWAY, "已放到目标文件夹，但没找到它，未能改名"))?;
            let result = drive.rename(&placed.fid, &dst_name).await;
            self.invalidate(&mount.drive_id);
            result?;
        }
        Ok(existed)
    }

    /// 上传到 path（完整文件路径）。父目录是根目录时按负载均衡策略挑网盘，失败就换下一个。
    /// skip_empty 时空文件直接跳过（返回 None）：网盘都不收空文件，而 Windows 资源管理器会先 PUT 一个空的
    pub(super) async fn upload(&self, path: &str, body: Body, overwrite: bool, skip_empty: bool) -> HubResult<Option<Item>> {
        let (parent, name) = split_parent(path)?;
        let name = file_name(&name)?.to_owned();
        let fixed = match self.resolve_dir(&parent).await? {
            Dir::In { mount, fid } => Some((mount, fid)),
            Dir::Root => None,
        };
        let temp = TempFile::new(&self.tmp_dir);
        let size = temp.write(body).await?;
        if size == 0 {
            if skip_empty {
                return Ok(None);
            }
            return Err(HubError::bad("网盘不接受空文件"));
        }
        let targets: Vec<(Mount, String)> = match fixed {
            Some(target) => vec![target],
            None => self
                .candidates(size)
                .into_iter()
                .map(|m| {
                    let fid = m.root_fid.clone();
                    (m, fid)
                })
                .collect(),
        };
        let mut last = None;
        for (mount, fid) in targets {
            match self.upload_to(&mount, &fid, &name, temp.path(), size, overwrite).await {
                Ok(file) => {
                    self.refresh_quota_later(mount.drive_id.clone());
                    let dir = if parent == "/" { format!("/{}", mount.name) } else { parent.clone() };
                    return Ok(Some(file_item(&dir, &mount, &file)));
                }
                Err(e) => {
                    eprintln!("[allpan] 集中盘上传「{name}」到 {} 失败：{}", mount.name, e.message);
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| HubError::new(StatusCode::SERVICE_UNAVAILABLE, "没有可写入的网盘")))
    }

    async fn upload_to(
        &self,
        mount: &Mount,
        fid: &str,
        name: &str,
        src: &Path,
        size: u64,
        overwrite: bool,
    ) -> HubResult<DriveFile> {
        let drive = self.drive(&mount.drive_id).await?;
        if let Some(existing) = self.find_child(mount, fid, name).await? {
            if existing.is_dir || !overwrite {
                return Err(HubError::conflict("已存在同名文件或文件夹"));
            }
            let result = drive.delete(&[existing.fid]).await;
            self.invalidate(&mount.drive_id);
            result?;
        }
        let ctx = UploadCtx {
            resume: None,
            progress: Arc::new(|_: UploadProgress| {}),
            checkpoint: Arc::new(|_: Option<Value>| {}),
            cancel: CancellationToken::new(),
        };
        let result = drive.upload(fid, name, src, ctx).await;
        self.invalidate(&mount.drive_id);
        result?;
        let placed = self.find_child(mount, fid, name).await.ok().flatten();
        Ok(placed.unwrap_or(DriveFile { fid: String::new(), name: name.to_owned(), is_dir: false, size: Some(size), time: None }))
    }

    fn candidates(&self, size: u64) -> Vec<Mount> {
        let strategy = self.config().strategy;
        let turn = self.turn.fetch_add(1, Ordering::Relaxed);
        // v4 UUID 来自系统随机数，拿来掷骰子足够
        let roll = Uuid::new_v4().as_u128() as u64;
        order_mounts(self.mounts(), strategy, size, turn, roll)
    }

    /// 上传后容量变了，后台刷新一下，下次按剩余空间挑网盘时更准
    fn refresh_quota_later(&self, drive_id: String) {
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = app.state::<DriveManager>().refresh_quota(&drive_id).await;
        });
    }

    /// 由本机转发网盘的下载地址，透传 Range。head 时只回元数据，不去请求网盘
    pub(super) async fn download(&self, path: &str, headers: &HeaderMap, head: bool, attachment: bool) -> HubResult<Response> {
        let Node::Entry { mount, file, .. } = self.resolve(path).await? else {
            return Err(HubError::bad("文件夹不能下载"));
        };
        if file.is_dir {
            return Err(HubError::bad("文件夹不能下载"));
        }
        let mime = mime_for(&file.name);
        let internal = |e: axum::http::Error| HubError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        let mut builder = Response::builder();
        if attachment {
            builder = builder.header(header::CONTENT_DISPOSITION, disposition(&file.name));
        }
        if head {
            builder = builder.status(StatusCode::OK).header(header::CONTENT_TYPE, mime).header(header::ACCEPT_RANGES, "bytes");
            if let Some(size) = file.size {
                builder = builder.header(header::CONTENT_LENGTH, size);
            }
            return builder.body(Body::empty()).map_err(internal);
        }
        let link = self.drive(&mount.drive_id).await?.download_link(&file.fid).await?;
        // 网盘给的地址必须是公网 http(s)，不能借集中盘去访问本机或内网
        crate::drive::public_url(&link.url)?;
        let mut request = self.http.get(&link.url);
        for (name, value) in &link.headers {
            request = request.header(*name, value);
        }
        if let Some(range) = headers.get(header::RANGE) {
            request = request.header(header::RANGE, range.clone());
        }
        let upstream = request.send().await.map_err(AppError::from)?;
        let status = upstream.status();
        if !status.is_success() && status != StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(HubError::new(StatusCode::BAD_GATEWAY, format!("网盘下载地址返回 HTTP {status}")));
        }
        builder = builder.status(status.as_u16());
        for name in [header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES, header::ETAG, header::LAST_MODIFIED] {
            if let Some(value) = upstream.headers().get(name.as_str()) {
                builder = builder.header(name, value.as_bytes());
            }
        }
        // 网盘常回 application/octet-stream，播放器靠类型判断能不能播，按扩展名补上
        let upstream_type =
            upstream.headers().get(header::CONTENT_TYPE.as_str()).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let content_type = if upstream_type.is_empty() || upstream_type.starts_with("application/octet-stream") {
            mime.to_owned()
        } else {
            upstream_type.to_owned()
        };
        builder = builder.header(header::CONTENT_TYPE, content_type);
        builder.body(Body::from_stream(upstream.bytes_stream())).map_err(internal)
    }

    /// 用网盘自己的分享功能生成分享链接；一次只能分享同一个网盘里的文件
    pub(super) async fn share(&self, paths: &[String], options: ShareOptions) -> HubResult<ShareLink> {
        let options = crate::commands::share_options(options)?;
        let mut target: Option<Mount> = None;
        let mut fids = Vec::new();
        for path in paths {
            let Node::Entry { mount, file, .. } = self.resolve(path).await? else {
                return Err(HubError::forbidden("不能分享根目录或网盘文件夹"));
            };
            match &target {
                Some(t) if t.drive_id != mount.drive_id => {
                    return Err(HubError::bad("一次只能分享同一个网盘里的文件"));
                }
                Some(_) => {}
                None => target = Some(mount),
            }
            fids.push(file.fid);
        }
        let mount = target.ok_or_else(|| HubError::bad("paths 不能为空"))?;
        Ok(self.drive(&mount.drive_id).await?.share(&fids, &options).await?)
    }

    /// 各网盘「我创建的分享」聚合（分享中心）。不支持的网盘 supported=false
    pub(super) async fn share_list(&self) -> HubResult<Value> {
        let manager = self.app.state::<DriveManager>();
        let mut buckets = Vec::new();
        for account in manager.list() {
            let drive = self.drive(&account.id).await?;
            let (supported, records, error) = match drive.list_my_shares().await {
                Ok(records) => (true, json!(records), None),
                Err(AppError::Unsupported(_)) => (false, json!([]), None),
                Err(e) => (true, json!([]), Some(e.to_string())),
            };
            buckets.push(json!({
                "driveId": account.id,
                "driveName": account.name,
                "supported": supported,
                "records": records,
                "error": error,
            }));
        }
        Ok(json!({ "buckets": buckets }))
    }

    /// 取消某个网盘上的分享（share_list 返回的 shareId）
    pub(super) async fn share_cancel(&self, drive_id: &str, share_ids: &[String]) -> HubResult<()> {
        self.drive(drive_id).await?.cancel_shares(share_ids).await?;
        Ok(())
    }

    /// 回收站列表。driveId 不给时聚合全部网盘；不支持的网盘 supported=false
    pub(super) async fn trash_list(&self, drive_id: Option<&str>) -> HubResult<Value> {
        let manager = self.app.state::<DriveManager>();
        let accounts: Vec<_> = manager
            .list()
            .into_iter()
            .filter(|a| drive_id.is_none_or(|id| a.id == id))
            .collect();
        let mut drives = Vec::new();
        for account in accounts {
            let drive = self.drive(&account.id).await?;
            let (supported, items, error) = match drive.list_trash().await {
                Ok(items) => (true, json!(items), None),
                Err(AppError::Unsupported(_)) => (false, json!([]), None),
                Err(e) => (true, json!([]), Some(e.to_string())),
            };
            drives.push(json!({
                "driveId": account.id,
                "driveName": account.name,
                "supported": supported,
                "items": items,
                "error": error,
            }));
        }
        Ok(json!({ "drives": drives }))
    }

    /// 把回收站里的文件恢复到原位置
    pub(super) async fn trash_restore(&self, drive_id: &str, fids: &[String]) -> HubResult<()> {
        self.drive(drive_id).await?.restore(fids).await?;
        Ok(())
    }

    /// 各网盘容量与用量：直接取账号列表，不打网盘接口
    pub(super) async fn quota(&self) -> HubResult<Value> {
        let accounts = self.app.state::<DriveManager>().list();
        let drives: Vec<Value> = accounts
            .iter()
            .map(|a| {
                json!({
                    "driveId": a.id,
                    "name": a.name,
                    "used": a.used,
                    "total": a.total,
                })
            })
            .collect();
        Ok(json!({ "drives": drives }))
    }

    /// 临时直链。要带账号 Cookie / Authorization 的不往外给，这类网盘只能走下载转发
    pub(super) async fn link(&self, path: &str) -> HubResult<Value> {
        let Node::Entry { mount, file, .. } = self.resolve(path).await? else {
            return Err(HubError::bad("文件夹没有下载地址"));
        };
        if file.is_dir {
            return Err(HubError::bad("文件夹没有下载地址"));
        }
        let link = self.drive(&mount.drive_id).await?.download_link(&file.fid).await?;
        let mut headers = serde_json::Map::new();
        let mut proxy_only = false;
        for (name, value) in &link.headers {
            if name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization") {
                proxy_only = true;
            } else {
                headers.insert((*name).to_owned(), Value::String(value.clone()));
            }
        }
        Ok(json!({
            "url": if proxy_only { Value::Null } else { Value::String(link.url) },
            "headers": headers,
            "size": link.size.or(file.size),
            "proxyOnly": proxy_only,
        }))
    }
}

/// 上传内容先落盘：各网盘的 upload 都从本地文件读（要算哈希、分片）。出错或断开时也会删掉
struct TempFile(PathBuf);

impl TempFile {
    fn new(dir: &Path) -> Self {
        Self(dir.join(Uuid::new_v4().simple().to_string()))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    async fn write(&self, body: Body) -> HubResult<u64> {
        let mut file = tokio::fs::File::create(&self.0).await.map_err(AppError::from)?;
        let mut stream = body.into_data_stream();
        let mut size = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| HubError::bad(format!("读取上传内容失败：{e}")))?;
            size += chunk.len() as u64;
            file.write_all(&chunk).await.map_err(AppError::from)?;
        }
        file.flush().await.map_err(AppError::from)?;
        Ok(size)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// 按策略排出候选顺序；放不下的挪到最后（容量是上次查到的，可能过时，所以不直接剔除）
fn order_mounts(mut list: Vec<Mount>, strategy: Strategy, size: u64, turn: usize, roll: u64) -> Vec<Mount> {
    match strategy {
        Strategy::MostFree => list.sort_by_key(|m| std::cmp::Reverse(m.free())),
        Strategy::RoundRobin => {
            if !list.is_empty() {
                let n = list.len();
                list.rotate_left(turn % n);
            }
        }
        Strategy::Weighted => {
            list.retain(|m| m.weight > 0);
            list.sort_by_key(|m| std::cmp::Reverse(m.weight));
            let total: u64 = list.iter().map(|m| u64::from(m.weight)).sum();
            if total > 0 {
                let mut point = roll % total;
                let picked = list.iter().position(|m| {
                    let weight = u64::from(m.weight);
                    if point < weight {
                        true
                    } else {
                        point -= weight;
                        false
                    }
                });
                if let Some(i) = picked {
                    let first = list.remove(i);
                    list.insert(0, first);
                }
            }
        }
        Strategy::Primary => {}
    }
    // 稳定排序，各策略排好的先后不变
    list.sort_by_key(|m| !m.fits(size));
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(name: &str, used: u64, total: u64, weight: u32) -> Mount {
        Mount { name: name.into(), drive_id: name.into(), root_fid: "0".into(), weight, used, total }
    }

    fn names(list: &[Mount]) -> Vec<&str> {
        list.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn strategies() {
        let list = vec![mount("a", 90, 100, 1), mount("b", 10, 100, 3), mount("c", 50, 100, 0)];
        assert_eq!(names(&order_mounts(list.clone(), Strategy::MostFree, 1, 0, 0)), ["b", "c", "a"]);
        assert_eq!(names(&order_mounts(list.clone(), Strategy::RoundRobin, 1, 1, 0)), ["b", "c", "a"]);
        assert_eq!(names(&order_mounts(list.clone(), Strategy::Primary, 1, 0, 0)), ["a", "b", "c"]);
        // 权重 0 的不参与；roll 落在 b 的区间（0..3）选 b，落在 a 的区间（3..4）选 a
        assert_eq!(names(&order_mounts(list.clone(), Strategy::Weighted, 1, 0, 1)), ["b", "a"]);
        assert_eq!(names(&order_mounts(list.clone(), Strategy::Weighted, 1, 0, 3)), ["a", "b"]);
        // 放不下的排到最后，容量未知的当放得下
        let list = vec![mount("a", 95, 100, 1), mount("b", 0, 0, 1)];
        assert_eq!(names(&order_mounts(list, Strategy::Primary, 20, 0, 0)), ["b", "a"]);
    }
}
