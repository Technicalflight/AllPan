//! REST 接口，统一返回 JSON：成功 `{ "code": 200, "data": … }`，失败 `{ "code": HTTP 状态码, "message": … }`。
//! 路径一律是集中盘路径（/网盘名/子路径），放在查询参数 path 或 JSON 请求体里。

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Extension, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{join_path, split_parent, Hub, HubError, HubResult, Op, Role};
use crate::drive::ShareOptions;

fn ok(data: impl serde::Serialize) -> Json<Value> {
    Json(json!({ "code": 200, "data": data }))
}

#[derive(Deserialize)]
pub(super) struct PathQuery {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
pub(super) struct DownloadQuery {
    path: String,
    /// true 时带 Content-Disposition，浏览器直接存成文件
    #[serde(default)]
    attachment: bool,
}

#[derive(Deserialize)]
pub(super) struct UploadQuery {
    /// 完整文件路径；放在根目录（如 /a.txt）时按负载均衡策略自动挑网盘
    path: String,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Deserialize)]
pub(super) struct MkdirBody {
    path: String,
    /// 已存在同名文件夹时直接返回它，而不是报冲突
    #[serde(default, rename = "existOk")]
    exist_ok: bool,
}

#[derive(Deserialize)]
pub(super) struct RenameBody {
    path: String,
    name: String,
}

#[derive(Deserialize)]
pub(super) struct PathsBody {
    paths: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ShareCancelBody {
    #[serde(rename = "driveId")]
    drive_id: String,
    #[serde(rename = "shareIds")]
    share_ids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct TrashQuery {
    #[serde(default, rename = "driveId")]
    drive_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct TrashRestoreBody {
    #[serde(rename = "driveId")]
    drive_id: String,
    fids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct TransferBody {
    paths: Vec<String>,
    /// 目标文件夹，必须和源文件在同一个网盘
    dst: String,
}

#[derive(Deserialize)]
pub(super) struct ShareBody {
    paths: Vec<String>,
    /// 留空为永久有效
    #[serde(default, rename = "expireDays")]
    expire_days: Option<u32>,
    /// 4 位字母或数字，留空不设
    #[serde(default)]
    password: Option<String>,
}

/// 当前密钥的权限：admin 或 reader
pub(super) async fn me(Extension(role): Extension<Role>) -> Json<Value> {
    ok(json!({ "role": role }))
}

pub(super) async fn share(State(hub): State<Arc<Hub>>, Json(body): Json<ShareBody>) -> HubResult<Json<Value>> {
    let options = ShareOptions { expire_days: body.expire_days, password: body.password };
    Ok(ok(hub.share(&body.paths, options).await?))
}

/// 成员网盘：文件夹名、容量、在负载均衡里的权重
pub(super) async fn drives(State(hub): State<Arc<Hub>>) -> Json<Value> {
    let list: Vec<Value> = hub
        .mounts()
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "path": join_path("/", &m.name),
                "driveId": m.drive_id,
                "used": m.used,
                "total": m.total,
                "free": m.free(),
                "weight": m.weight,
            })
        })
        .collect();
    ok(json!({ "strategy": hub.config().strategy, "drives": list }))
}

pub(super) async fn list(State(hub): State<Arc<Hub>>, Query(q): Query<PathQuery>) -> HubResult<Json<Value>> {
    let items = hub.list_dir(&q.path).await?;
    Ok(ok(json!({ "path": super::normalize(&q.path)?, "items": items })))
}

pub(super) async fn stat(State(hub): State<Arc<Hub>>, Query(q): Query<PathQuery>) -> HubResult<Json<Value>> {
    Ok(ok(hub.stat(&q.path).await?))
}

pub(super) async fn mkdir(State(hub): State<Arc<Hub>>, Json(body): Json<MkdirBody>) -> HubResult<Json<Value>> {
    let (item, created) = hub.mkdir(&body.path, body.exist_ok).await?;
    Ok(ok(json!({ "item": item, "created": created })))
}

pub(super) async fn rename(State(hub): State<Arc<Hub>>, Json(body): Json<RenameBody>) -> HubResult<Json<Value>> {
    hub.rename(&body.path, &body.name).await?;
    let (parent, _) = split_parent(&body.path)?;
    Ok(ok(json!({ "path": join_path(&parent, body.name.trim()) })))
}

pub(super) async fn move_files(State(hub): State<Arc<Hub>>, Json(body): Json<TransferBody>) -> HubResult<Json<Value>> {
    hub.transfer(Op::Move, &body.paths, &body.dst).await?;
    Ok(ok(Value::Null))
}

pub(super) async fn copy_files(State(hub): State<Arc<Hub>>, Json(body): Json<TransferBody>) -> HubResult<Json<Value>> {
    hub.transfer(Op::Copy, &body.paths, &body.dst).await?;
    Ok(ok(Value::Null))
}

pub(super) async fn delete(State(hub): State<Arc<Hub>>, Json(body): Json<PathsBody>) -> HubResult<Json<Value>> {
    if body.paths.is_empty() {
        return Err(HubError::bad("paths 不能为空"));
    }
    hub.delete(&body.paths).await?;
    Ok(ok(Value::Null))
}

/// 请求体就是文件内容（PUT 或 POST，不是表单）
pub(super) async fn upload(
    State(hub): State<Arc<Hub>>,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> HubResult<Json<Value>> {
    let item = hub.upload(&q.path, body, q.overwrite, false).await?;
    Ok(ok(item))
}

pub(super) async fn download(
    State(hub): State<Arc<Hub>>,
    Query(q): Query<DownloadQuery>,
    headers: HeaderMap,
) -> HubResult<Response> {
    hub.download(&q.path, &headers, false, q.attachment).await
}

pub(super) async fn link(State(hub): State<Arc<Hub>>, Query(q): Query<PathQuery>) -> HubResult<Json<Value>> {
    Ok(ok(hub.link(&q.path).await?))
}

/// 各网盘容量与用量
pub(super) async fn quota(State(hub): State<Arc<Hub>>) -> HubResult<Json<Value>> {
    Ok(ok(hub.quota().await?))
}

/// 各网盘「我创建的分享」聚合
pub(super) async fn share_list(State(hub): State<Arc<Hub>>) -> HubResult<Json<Value>> {
    Ok(ok(hub.share_list().await?))
}

pub(super) async fn share_cancel(
    State(hub): State<Arc<Hub>>,
    Json(body): Json<ShareCancelBody>,
) -> HubResult<Json<Value>> {
    hub.share_cancel(&body.drive_id, &body.share_ids).await?;
    Ok(ok(json!({ "canceled": body.share_ids })))
}

pub(super) async fn trash_list(State(hub): State<Arc<Hub>>, Query(q): Query<TrashQuery>) -> HubResult<Json<Value>> {
    Ok(ok(hub.trash_list(q.drive_id.as_deref()).await?))
}

pub(super) async fn trash_restore(
    State(hub): State<Arc<Hub>>,
    Json(body): Json<TrashRestoreBody>,
) -> HubResult<Json<Value>> {
    hub.trash_restore(&body.drive_id, &body.fids).await?;
    Ok(ok(json!({ "restored": body.fids })))
}
