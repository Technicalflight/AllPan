//! MCP（Model Context Protocol）服务，挂在 /mcp，让 Codex、Claude、Cursor 等 AI 客户端直接操作集中盘。
//! 传输用 Streamable HTTP：客户端 POST JSON-RPC，这里直接回 JSON，不开 SSE 流、不建会话。
//! 鉴权和其他接口一样（Bearer 密钥或 ?key=）；只读密钥只能看到、调用只读工具。
//!
//! Agent 设计：initialize 返回的 instructions 和提示词模板都按「感知 → 规划 → 确认 → 执行 → 核对」组织，
//! 删除、移动、覆盖、分享这类改动要求 AI 先把清单给用户确认。

use std::collections::VecDeque;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use percent_encoding::utf8_percent_encode;
use serde_json::{json, Map, Value};

use super::{cross_site, join_path, normalize, split_parent, Hub, HubError, HubResult, Op, Role, SEGMENT};
use crate::drive::ShareOptions;
use crate::error::AppError;

/// 支持的协议版本，新的在前；客户端要的版本不在这里时回最新的，由客户端决定要不要断开
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// write_text 的内容放在 JSON 里，请求体留点余量
const BODY_LIMIT: usize = 4 * 1024 * 1024;
const READ_DEFAULT: usize = 64 * 1024;
const READ_MAX: usize = 1024 * 1024;
const WRITE_MAX: usize = 1024 * 1024;
/// search 一次最多翻多少个文件夹，免得把网盘接口刷到限流
const SEARCH_DIRS: usize = 400;

struct ToolDef {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// 需要管理员密钥
    admin: bool,
    /// 删除这类不可撤销的操作
    destructive: bool,
    schema: Value,
}

fn tools() -> Vec<ToolDef> {
    let path = |description: &str| json!({ "type": "string", "description": description });
    let paths = |description: &str| {
        json!({ "type": "array", "items": { "type": "string" }, "minItems": 1, "description": description })
    };
    let object = |properties: Value, required: &[&str]| {
        json!({ "type": "object", "properties": properties, "required": required })
    };
    let tool = |name, title, description, admin, destructive, schema| ToolDef { name, title, description, admin, destructive, schema };
    vec![
        tool(
            "hub_info",
            "集中盘概况",
            "当前密钥的权限、往根目录上传时的负载均衡策略，以及每个成员网盘的根路径和已用、总共、剩余容量。开始任务前先调用它了解有哪些网盘。",
            false,
            false,
            object(json!({}), &[]),
        ),
        tool(
            "list_dir",
            "列出文件夹",
            "列出文件夹里的文件和子文件夹（名称、路径、是否文件夹、大小、修改时间、所在网盘）。根目录 / 下每个网盘是一个文件夹。",
            false,
            false,
            object(json!({ "path": path("文件夹路径，例如 / 或 /阿里云盘/电影，默认 /") }), &[]),
        ),
        tool(
            "stat",
            "查看文件信息",
            "查看单个文件或文件夹的信息。",
            false,
            false,
            object(json!({ "path": path("文件或文件夹路径") }), &["path"]),
        ),
        tool(
            "search",
            "按文件名查找",
            "在某个文件夹下逐层查找文件名包含关键字的文件和文件夹（不区分大小写）。会逐个请求网盘目录，范围越大越慢：能确定大概位置时把 path 缩小到具体网盘或子目录。",
            false,
            false,
            object(
                json!({
                    "keyword": { "type": "string", "description": "文件名关键字" },
                    "path": path("从哪个文件夹开始找，默认 /（所有网盘）"),
                    "maxDepth": { "type": "integer", "minimum": 1, "maximum": 8, "description": "最多往下找几层，默认 4" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "最多返回多少条，默认 50" },
                }),
                &["keyword"],
            ),
        ),
        tool(
            "read_text",
            "读取文本文件",
            "读取文本文件（txt、md、字幕、配置、日志等）的开头部分，默认 64 KB，最多 1 MB。二进制文件请用 get_link。",
            false,
            false,
            object(
                json!({
                    "path": path("文件路径"),
                    "maxBytes": { "type": "integer", "minimum": 1, "maximum": READ_MAX, "description": "最多读多少字节，默认 65536" },
                }),
                &["path"],
            ),
        ),
        tool(
            "get_link",
            "获取下载地址",
            "获取文件的下载地址：proxyUrl 经集中盘转发、支持断点续传，请求时要带同样的访问密钥；direct 是网盘的临时直链（有时效，部分网盘不提供）。",
            false,
            false,
            object(json!({ "path": path("文件路径") }), &["path"]),
        ),
        tool(
            "mkdir",
            "新建文件夹",
            "新建文件夹，上级文件夹必须已存在；同名文件夹已存在时直接返回它。不能在根目录新建（根目录里是网盘）。",
            true,
            false,
            object(json!({ "path": path("新文件夹的完整路径，例如 /阿里云盘/电影/2024") }), &["path"]),
        ),
        tool(
            "rename",
            "重命名",
            "重命名文件或文件夹（只改名字，不移动位置）。",
            true,
            false,
            object(
                json!({ "path": path("要改名的文件或文件夹路径"), "name": { "type": "string", "description": "新名字，不能包含 / 或 \\" } }),
                &["path", "name"],
            ),
        ),
        tool(
            "move",
            "移动",
            "把文件或文件夹移动到另一个文件夹。源和目标必须在同一个网盘里，目标里已有同名项目会失败。",
            true,
            false,
            object(json!({ "paths": paths("要移动的路径"), "dst": path("目标文件夹路径") }), &["paths", "dst"]),
        ),
        tool(
            "copy",
            "复制",
            "把文件或文件夹复制到另一个文件夹。源和目标必须在同一个网盘里。",
            true,
            false,
            object(json!({ "paths": paths("要复制的路径"), "dst": path("目标文件夹路径") }), &["paths", "dst"]),
        ),
        tool(
            "delete",
            "删除",
            "删除文件或文件夹（进对应网盘的回收站）。调用前必须把要删除的完整清单给用户确认。",
            true,
            true,
            object(json!({ "paths": paths("要删除的路径") }), &["paths"]),
        ),
        tool(
            "share",
            "生成分享链接",
            "用网盘自己的分享功能生成分享链接，任何拿到链接的人都能访问。一次只能分享同一个网盘里的文件；调用前先让用户确认分享内容。",
            true,
            false,
            object(
                json!({
                    "paths": paths("要分享的路径（同一个网盘内）"),
                    "expireDays": { "type": "integer", "minimum": 1, "description": "有效天数，不填为永久" },
                    "password": { "type": "string", "description": "4 位字母或数字的提取码，不填则不设" },
                }),
                &["paths"],
            ),
        ),
        tool(
            "quota",
            "查看网盘容量",
            "列出全部成员网盘的容量与已用空间。",
            false,
            false,
            object(json!({}), &[]),
        ),
        tool(
            "share_list",
            "查看我的分享",
            "列出各网盘里已创建的分享链接（分享中心），包含分享 ID 和提取码。",
            true,
            false,
            object(json!({}), &[]),
        ),
        tool(
            "share_cancel",
            "取消分享",
            "取消已创建的分享链接，链接立即失效。调用前必须把要取消的清单给用户确认。",
            true,
            true,
            object(
                json!({
                    "driveId": { "type": "string", "description": "分享所在的网盘 ID（先用 share_list 查）" },
                    "shareIds": paths("要取消的分享 ID（share_list 返回的 shareId）"),
                }),
                &["driveId", "shareIds"],
            ),
        ),
        tool(
            "trash_list",
            "查看回收站",
            "列出网盘回收站里的文件（名称、fid、删除相关时间）。driveId 不填时列出全部网盘的回收站。",
            false,
            false,
            object(json!({ "driveId": { "type": "string", "description": "网盘 ID（drives 工具返回的 driveId），不填为全部网盘" } }), &[]),
        ),
        tool(
            "trash_restore",
            "恢复回收站文件",
            "把回收站里的文件恢复到原位置。调用前必须把要恢复的完整清单给用户确认。",
            true,
            false,
            object(
                json!({
                    "driveId": { "type": "string", "description": "网盘 ID" },
                    "fids": paths("回收站条目的 fid（trash_list 返回）"),
                }),
                &["driveId", "fids"],
            ),
        ),
        tool(
            "write_text",
            "写入文本文件",
            "把文本内容保存成文件（最多 1 MB），例如笔记、清单、字幕。路径放在根目录（如 /笔记.md）时按负载均衡策略自动挑网盘。已存在同名文件时默认失败，overwrite 为 true 才覆盖。",
            true,
            false,
            object(
                json!({
                    "path": path("文件完整路径"),
                    "content": { "type": "string", "description": "文件内容（UTF-8）" },
                    "overwrite": { "type": "boolean", "description": "已存在时是否覆盖，默认 false" },
                }),
                &["path", "content"],
            ),
        ),
    ]
}

fn visible_tools(role: Role) -> Vec<ToolDef> {
    tools().into_iter().filter(|t| role == Role::Admin || !t.admin).collect()
}

fn tool_json(t: &ToolDef) -> Value {
    json!({
        "name": t.name,
        "title": t.title,
        "description": t.description,
        "inputSchema": t.schema,
        "annotations": {
            "title": t.title,
            "readOnlyHint": !t.admin,
            "destructiveHint": t.destructive,
            "openWorldHint": true,
        },
    })
}

struct PromptDef {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// （参数名，说明，是否必填）
    args: &'static [(&'static str, &'static str, bool)],
}

const PROMPTS: &[PromptDef] = &[
    PromptDef {
        name: "organize_folder",
        title: "整理文件夹",
        description: "先查看现状、给出整理方案，经你确认后再新建文件夹并移动文件，最后核对结果（需要管理员密钥）",
        args: &[("path", "要整理的文件夹路径", true), ("goal", "整理目标，例如“按年份归类”，不填则按文件类型归类", false)],
    },
    PromptDef {
        name: "find_files",
        title: "查找文件",
        description: "根据描述在各个网盘里找文件，列出完整路径、大小和时间",
        args: &[("query", "要找什么，例如“去年的发票 PDF”", true), ("path", "从哪个文件夹开始找，不填则全部网盘", false)],
    },
    PromptDef {
        name: "share_files",
        title: "查找并分享",
        description: "找到要分享的文件，确认后生成网盘分享链接并整理提取码和到期时间（需要管理员密钥）",
        args: &[("what", "要分享什么", true), ("expireDays", "有效天数，不填为永久", false)],
    },
    PromptDef {
        name: "storage_report",
        title: "容量报告",
        description: "汇总每个网盘的用量，标出快满的网盘，并给出平衡建议（只给建议，不改动文件）",
        args: &[],
    },
    PromptDef {
        name: "find_duplicates",
        title: "查找重复文件",
        description: "逐层检查文件名和大小都相同的疑似重复文件，只汇报；你确认后才删除",
        args: &[("path", "要检查的文件夹路径", true)],
    },
];

fn prompt_json(p: &PromptDef) -> Value {
    let args: Vec<Value> = p
        .args
        .iter()
        .map(|(name, description, required)| json!({ "name": name, "description": description, "required": required }))
        .collect();
    json!({ "name": p.name, "title": p.title, "description": p.description, "arguments": args })
}

fn text_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// 提示词模板展开成一条用户消息
fn render_prompt(name: &str, args: &Map<String, Value>) -> Result<(&'static str, String), RpcError> {
    let def = PROMPTS.iter().find(|p| p.name == name).ok_or_else(|| RpcError::new(-32602, format!("未知提示词：{name}")))?;
    for (key, _, required) in def.args {
        if *required && text_arg(args, key).is_none() {
            return Err(RpcError::new(-32602, format!("缺少参数 {key}")));
        }
    }
    let arg = |key: &str| text_arg(args, key).unwrap_or_default();
    let text = match name {
        "organize_folder" => {
            let goal = if arg("goal").is_empty() {
                "按文件类型（视频、图片、音乐、文档、压缩包等）归类。".to_owned()
            } else {
                format!("整理目标：{}。", arg("goal"))
            };
            format!(
                "请帮我整理集中盘里的文件夹「{path}」。{goal}\n\
                 按下面的步骤做，每一步都以工具返回的真实结果为准：\n\
                 1. 感知：用 list_dir 查看「{path}」的内容（子文件夹按需再看一层），统计文件类型和数量。\n\
                 2. 规划：给出整理方案——要新建哪些文件夹、每个文件移到哪里。移动只能在同一个网盘内。\n\
                 3. 确认：把方案用清单发给我，等我明确同意后再动手。整个过程不要删除任何文件。\n\
                 4. 执行：用 mkdir 新建文件夹，用 move 移动（目标相同的文件合并成一次调用）。\n\
                 5. 核对：再用 list_dir 检查结果，汇报成功和失败的项目。",
                path = arg("path"),
            )
        }
        "find_files" => {
            let start = if arg("path").is_empty() { String::new() } else { format!("先从「{}」开始找。", arg("path")) };
            format!(
                "帮我在集中盘里找：{query}。{start}\n\
                 1. 先调用 hub_info 看有哪些网盘；能判断出大概位置时直接用 list_dir 进去看，比全盘搜索快。\n\
                 2. 用 search 按文件名关键字查找，可以换几个同义关键词，范围尽量小。\n\
                 3. 列出找到的文件：完整路径、大小、修改时间；没找到就说明找过哪些地方。",
                query = arg("query"),
            )
        }
        "share_files" => {
            let expire = if arg("expireDays").is_empty() {
                "有效期永久".to_owned()
            } else {
                format!("有效期 {} 天", arg("expireDays"))
            };
            format!(
                "帮我把「{what}」分享出去，{expire}。\n\
                 1. 用 search 或 list_dir 找到对应的文件或文件夹，把路径列给我确认。\n\
                 2. 一次分享只能包含同一个网盘里的文件；分布在多个网盘时按网盘分别生成。\n\
                 3. 我确认后调用 share 生成链接，把链接、提取码和到期时间整理给我。",
                what = arg("what"),
            )
        }
        "storage_report" => "请给我一份集中盘的容量报告。\n\
             1. 调用 hub_info 获取每个网盘的已用、总共和剩余容量。\n\
             2. 用表格列出每个网盘的使用率，标出超过 90% 的网盘。\n\
             3. 结合当前负载均衡策略给出建议（比如哪些内容适合挪到空间更多的网盘，或者是否该换策略）。只给建议，不要移动或删除文件。"
            .to_owned(),
        "find_duplicates" => format!(
            "帮我检查「{path}」里的重复文件。\n\
             1. 用 list_dir 逐层查看（最多 3 层），文件名和大小都相同的视为疑似重复。\n\
             2. 按组列出疑似重复文件的完整路径和大小，并建议每组保留哪一个。\n\
             3. 只汇报，不要删除。等我明确说出要删哪些之后，再用 delete 删除并用 list_dir 核对。",
            path = arg("path"),
        ),
        _ => unreachable!("PROMPTS 里的每一项都要有模板"),
    };
    Ok((def.description, text))
}

/// initialize 返回给 AI 的工作说明
fn instructions(role: Role) -> String {
    let permission = match role {
        Role::Admin => "当前密钥：管理员，可以使用全部工具。",
        Role::Reader => "当前密钥：只读，只能浏览、查找、读取和获取下载地址，不能修改任何文件；需要修改时请告诉用户换成管理员密钥。",
    };
    format!(
        "你连接的是 AllPan 集中盘：用户把多个网盘（阿里云盘、百度网盘、夸克等）合成了一个虚拟盘。\n\
         路径规则：根目录 / 下每个网盘是一个文件夹，例如 /阿里云盘/电影/a.mp4；用 / 分隔，不能包含 ..。\n\
         工作方式（感知 → 规划 → 确认 → 执行 → 核对）：\n\
         1. 先感知：用 hub_info 了解有哪些网盘，用 list_dir、search 查清现状，不要凭空猜路径。\n\
         2. 再规划：多步操作先列出计划（动哪些文件、怎么动）。\n\
         3. 删除、移动、覆盖写入、生成分享链接之前，把清单发给用户确认，得到同意后再执行。\n\
         4. 移动和复制只能在同一个网盘内进行；需要跨网盘时先告诉用户。\n\
         5. 执行后用 list_dir 核对结果，向用户汇报做了什么、哪些失败了。\n\
         6. 预计要调用工具超过 15 次时，先汇报进度再继续；search 会逐层请求网盘，尽量缩小范围。\n\
         {permission}"
    )
}

fn guide(role: Role) -> String {
    let mut out = String::from("# AllPan 集中盘使用指南\n\n");
    out.push_str(&instructions(role));
    out.push_str("\n\n## 可用工具\n\n");
    for t in visible_tools(role) {
        out.push_str(&format!("- `{}`（{}）：{}\n", t.name, t.title, t.description));
    }
    out.push_str("\n## 提示词模板\n\n");
    for p in PROMPTS {
        out.push_str(&format!("- `{}`（{}）：{}\n", p.name, p.title, p.description));
    }
    out
}

fn resources() -> Value {
    json!([
        {
            "uri": "allpan://guide",
            "name": "guide",
            "title": "集中盘使用指南",
            "description": "路径规则、当前权限、每个工具的限制和推荐的工作流程",
            "mimeType": "text/markdown",
        },
        {
            "uri": "allpan://drives",
            "name": "drives",
            "title": "成员网盘与容量",
            "description": "每个网盘的根路径、已用、总共和剩余容量，以及负载均衡策略",
            "mimeType": "application/json",
        },
    ])
}

fn negotiate(requested: Option<&str>) -> &'static str {
    requested.and_then(|r| VERSIONS.iter().find(|v| **v == r)).copied().unwrap_or(VERSIONS[0])
}

/// 集中盘页面展示用：工具、提示词、资源清单
pub(super) fn catalog() -> Value {
    let tools: Vec<Value> = tools()
        .iter()
        .map(|t| json!({ "name": t.name, "title": t.title, "description": t.description, "admin": t.admin, "destructive": t.destructive }))
        .collect();
    let prompts: Vec<Value> =
        PROMPTS.iter().map(|p| json!({ "name": p.name, "title": p.title, "description": p.description })).collect();
    json!({ "protocolVersion": VERSIONS[0], "tools": tools, "prompts": prompts, "resources": resources() })
}

struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

fn error_obj(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn tool_ok(value: Value) -> Value {
    let text = match value {
        Value::String(s) => s,
        other => serde_json::to_string_pretty(&other).unwrap_or_default(),
    };
    tool_result(text, false)
}

/// 路径类参数：取出并立即过 normalize 守卫（拒绝 ".."），返回归一化后的 owned 串
fn path_arg(args: &Value, key: &str) -> HubResult<String> {
    normalize(str_arg(args, key)?)
}

fn str_arg<'a>(args: &'a Value, key: &str) -> HubResult<&'a str> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| HubError::bad(format!("缺少参数 {key}")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// 模型有时把数字写成字符串，两种都认
fn uint_arg(args: &Value, key: &str) -> Option<u64> {
    match args.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn bool_arg(args: &Value, key: &str) -> bool {
    match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// 路径列表；只给了一个字符串也接受
fn paths_arg(args: &Value, key: &str) -> HubResult<Vec<String>> {
    let list: Vec<String> = match args.get(key) {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    if list.is_empty() {
        return Err(HubError::bad(format!("缺少参数 {key}（路径列表）")));
    }
    // 逐条过 normalize 守卫（拒绝 ".."），就地消灭穿越尝试
    let list = list.into_iter().map(|p| normalize(&p).map(|_| p)).collect::<HubResult<Vec<_>>>()?;
    Ok(list)
}

fn to_json(value: impl serde::Serialize) -> HubResult<Value> {
    Ok(serde_json::to_value(value).map_err(AppError::from)?)
}

/// 生成给 AI 的下载地址用；Host 是客户端连进来时用的地址
fn base_url(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|h| !h.is_empty() && !h.contains(['/', ' ']))
        .map_or_else(|| "http://127.0.0.1:8899".to_owned(), |h| format!("http://{h}"))
}

fn accepted() -> Response {
    StatusCode::ACCEPTED.into_response()
}

pub(super) async fn handle(State(hub): State<Arc<Hub>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    if parts.method != Method::POST {
        let mut response =
            (StatusCode::METHOD_NOT_ALLOWED, "MCP 只接受 POST（Streamable HTTP，不提供 SSE 流）").into_response();
        response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST"));
        return response;
    }
    // 防 DNS 重绑定：浏览器里别的网站发来的请求一律拒绝
    if cross_site(&parts.headers) {
        return HubError::forbidden("拒绝来自其他网站的请求").into_response();
    }
    let ctx = Ctx {
        hub: &hub,
        // 鉴权层放进来的；拿不到按只读处理
        role: parts.extensions.get::<Role>().copied().unwrap_or(Role::Reader),
        base: base_url(&parts.headers),
    };
    let Ok(bytes) = axum::body::to_bytes(body, BODY_LIMIT).await else {
        return Json(error_obj(Value::Null, -32700, "请求体过大或读取失败")).into_response();
    };
    let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
        return Json(error_obj(Value::Null, -32700, "不是合法的 JSON")).into_response();
    };
    match message {
        // 老版本协议允许批量
        Value::Array(batch) => {
            if batch.is_empty() {
                return Json(error_obj(Value::Null, -32600, "空的批量请求")).into_response();
            }
            let mut replies = Vec::new();
            for item in batch {
                if let Some(reply) = ctx.dispatch(item).await {
                    replies.push(reply);
                }
            }
            if replies.is_empty() { accepted() } else { Json(Value::Array(replies)).into_response() }
        }
        single => match ctx.dispatch(single).await {
            Some(reply) => Json(reply).into_response(),
            None => accepted(),
        },
    }
}

struct Ctx<'a> {
    hub: &'a Hub,
    role: Role,
    base: String,
}

impl Ctx<'_> {
    /// 通知和客户端发来的响应不用回，返回 None
    async fn dispatch(&self, message: Value) -> Option<Value> {
        let Value::Object(obj) = message else {
            return Some(error_obj(Value::Null, -32600, "请求必须是 JSON 对象"));
        };
        let method = obj.get("method").and_then(Value::as_str)?;
        let id = obj.get("id").cloned()?;
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        Some(match self.call(method, &params).await {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(e) => error_obj(id, e.code, &e.message),
        })
    }

    async fn call(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": negotiate(params.get("protocolVersion").and_then(Value::as_str)),
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "listChanged": false, "subscribe": false },
                    "prompts": { "listChanged": false },
                },
                "serverInfo": { "name": "allpan", "title": "AllPan 集中盘", "version": env!("CARGO_PKG_VERSION") },
                "instructions": instructions(self.role),
            })),
            "ping" | "logging/setLevel" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": visible_tools(self.role).iter().map(tool_json).collect::<Vec<_>>() })),
            "tools/call" => self.call_tool(params).await,
            "resources/list" => Ok(json!({ "resources": resources() })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "resources/read" => self.read_resource(params),
            "prompts/list" => Ok(json!({ "prompts": PROMPTS.iter().map(prompt_json).collect::<Vec<_>>() })),
            "prompts/get" => {
                let name = params.get("name").and_then(Value::as_str).ok_or_else(|| RpcError::new(-32602, "缺少 name"))?;
                let empty = Map::new();
                let args = params.get("arguments").and_then(Value::as_object).unwrap_or(&empty);
                let (description, text) = render_prompt(name, args)?;
                Ok(json!({
                    "description": description,
                    "messages": [{ "role": "user", "content": { "type": "text", "text": text } }],
                }))
            }
            _ => Err(RpcError::new(-32601, "不支持的方法")),
        }
    }

    fn read_resource(&self, params: &Value) -> Result<Value, RpcError> {
        let uri = params.get("uri").and_then(Value::as_str).ok_or_else(|| RpcError::new(-32602, "缺少 uri"))?;
        let (mime, text) = match uri {
            "allpan://guide" => ("text/markdown", guide(self.role)),
            "allpan://drives" => ("application/json", serde_json::to_string_pretty(&self.info()).unwrap_or_default()),
            _ => return Err(RpcError::new(-32002, "找不到资源")),
        };
        Ok(json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] }))
    }

    /// 工具自己的错误放进结果里（isError），让 AI 看得到原因、自己调整
    async fn call_tool(&self, params: &Value) -> Result<Value, RpcError> {
        let name = params.get("name").and_then(Value::as_str).ok_or_else(|| RpcError::new(-32602, "缺少工具名 name"))?;
        let def = tools().into_iter().find(|t| t.name == name).ok_or_else(|| {
            eprintln!("[allpan] MCP 未知工具：{name}");
            RpcError::new(-32602, "未知工具")
        })?;
        if def.admin && self.role != Role::Admin {
            return Ok(tool_result("当前是只读密钥，不能修改文件；需要的话请让用户换成管理员密钥".into(), true));
        }
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        Ok(match self.run_tool(name, &args).await {
            Ok(value) => tool_ok(value),
            Err(e) => {
                eprintln!("[allpan] MCP 工具 {name} 失败：{}", e.message);
                tool_result(e.message, true)
            }
        })
    }

    fn info(&self) -> Value {
        let size = |bytes: u64| super::dav::human_size(bytes);
        let drives: Vec<Value> = self
            .hub
            .mounts()
            .iter()
            .map(|m| {
                json!({
                    "name": m.name,
                    "path": join_path("/", &m.name),
                    "used": size(m.used),
                    "total": if m.total > 0 { size(m.total) } else { "未知".into() },
                    "free": m.free().map_or_else(|| "未知".into(), size),
                    "freeBytes": m.free(),
                })
            })
            .collect();
        json!({
            "role": self.role,
            "strategy": self.hub.config().strategy,
            "uploadToRoot": "往根目录直接写文件（如 /a.txt）时按 strategy 自动挑网盘",
            "drives": drives,
        })
    }

    async fn run_tool(&self, name: &str, args: &Value) -> HubResult<Value> {
        let hub = self.hub;
        // 纵深防御：所有路径参数在工具分发前先过一遍 normalize 守卫
        // （segments() 显式拒绝 ".."，让穿越尝试在这里就地失败，而不是等下游）
        for key in ["path", "paths", "dst"] {
            if let Some(value) = args.get(key) {
                match value {
                    Value::String(s) => {
                        normalize(s)?;
                    }
                    Value::Array(list) => {
                        for item in list {
                            if let Some(s) = item.as_str() {
                                normalize(s)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        match name {
            "hub_info" => Ok(self.info()),
            "list_dir" => {
                let path = opt_str(args, "path").unwrap_or("/");
                let items = hub.list_dir(path).await?;
                Ok(json!({ "path": normalize(path)?, "count": items.len(), "items": items }))
            }
            "stat" => to_json(hub.stat(&path_arg(args, "path")?).await?),
            "search" => self.search(args).await,
            "read_text" => self.read_text(args).await,
            "get_link" => {
                let item = hub.stat(&path_arg(args, "path")?).await?;
                if item.is_dir {
                    return Err(HubError::bad("这是文件夹，没有下载地址"));
                }
                let proxy = format!("{}/api/fs/download?path={}", self.base, utf8_percent_encode(&item.path, SEGMENT));
                let direct = hub.link(&item.path).await.ok();
                Ok(json!({
                    "path": item.path,
                    "proxyUrl": proxy,
                    "proxyNote": "经集中盘转发，支持 Range；请求时要带同样的访问密钥（请求头 Authorization: Bearer 密钥），加 &attachment=true 存成附件",
                    "direct": direct,
                }))
            }
            "mkdir" => {
                let (item, created) = hub.mkdir(&path_arg(args, "path")?, true).await?;
                Ok(json!({ "item": item, "created": created }))
            }
            "rename" => {
                let path = path_arg(args, "path")?;
                let new_name = str_arg(args, "name")?;
                hub.rename(&path, new_name).await?;
                let (parent, _) = split_parent(&path)?;
                Ok(json!({ "path": join_path(&parent, new_name.trim()) }))
            }
            "move" | "copy" => {
                let paths = paths_arg(args, "paths")?;
                let dst = str_arg(args, "dst")?;
                let op = if name == "move" { Op::Move } else { Op::Copy };
                hub.transfer(op, &paths, dst).await?;
                Ok(json!({ "done": paths, "dst": normalize(dst)? }))
            }
            "delete" => {
                let paths = paths_arg(args, "paths")?;
                hub.delete(&paths).await?;
                Ok(json!({ "deleted": paths, "note": "已移到对应网盘的回收站" }))
            }
            "share" => {
                let options = ShareOptions {
                    expire_days: uint_arg(args, "expireDays").filter(|d| *d > 0).and_then(|d| u32::try_from(d).ok()),
                    password: opt_str(args, "password").map(str::to_owned),
                };
                to_json(hub.share(&paths_arg(args, "paths")?, options).await?)
            }
            "quota" => Ok(self.hub.quota().await?),
            "share_list" => Ok(self.hub.share_list().await?),
            "share_cancel" => {
                let drive_id = str_arg(args, "driveId")?;
                let share_ids = paths_arg(args, "shareIds")?;
                self.hub.share_cancel(drive_id, &share_ids).await?;
                Ok(json!({ "canceled": share_ids, "note": "链接已失效" }))
            }
            "trash_list" => Ok(self.hub.trash_list(opt_str(args, "driveId")).await?),
            "trash_restore" => {
                let drive_id = str_arg(args, "driveId")?;
                let fids = paths_arg(args, "fids")?;
                self.hub.trash_restore(drive_id, &fids).await?;
                Ok(json!({ "restored": fids, "note": "已恢复到原位置" }))
            }
            "write_text" => {
                let content = str_arg(args, "content")?;
                if content.len() > WRITE_MAX {
                    return Err(HubError::bad("内容超过 1 MB，请拆成多个文件"));
                }
                let item = hub
                    .upload(&path_arg(args, "path")?, Body::from(content.to_owned()), bool_arg(args, "overwrite"), false)
                    .await?;
                Ok(json!({ "item": item }))
            }
            _ => Err(HubError::bad("未知工具")),
        }
    }

    /// 广度优先逐层找，翻过的文件夹数和返回条数都有上限
    async fn search(&self, args: &Value) -> HubResult<Value> {
        let keyword = str_arg(args, "keyword")?.trim().to_lowercase();
        if keyword.is_empty() {
            return Err(HubError::bad("keyword 不能为空"));
        }
        let root = normalize(opt_str(args, "path").unwrap_or("/"))?;
        let max_depth = uint_arg(args, "maxDepth").unwrap_or(4).clamp(1, 8) as usize;
        let limit = uint_arg(args, "limit").unwrap_or(50).clamp(1, 200) as usize;
        let mut queue = VecDeque::from([(root.clone(), 0usize)]);
        let mut found = Vec::new();
        let mut errors = Vec::new();
        let mut scanned = 0;
        while let Some((dir, depth)) = queue.pop_front() {
            if found.len() >= limit || scanned >= SEARCH_DIRS {
                queue.push_front((dir, depth));
                break;
            }
            scanned += 1;
            let items = match self.hub.list_dir(&dir).await {
                Ok(items) => items,
                Err(e) if dir == root => return Err(e),
                // 某个子文件夹打不开不影响其他的
                Err(e) => {
                    errors.push(json!({ "path": dir, "error": e.message }));
                    continue;
                }
            };
            for item in items {
                if item.is_dir && depth + 1 < max_depth {
                    queue.push_back((item.path.clone(), depth + 1));
                }
                if item.name.to_lowercase().contains(&keyword) {
                    found.push(item);
                    if found.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(json!({
            "keyword": keyword,
            "path": root,
            "scannedFolders": scanned,
            // 还有没翻完的文件夹，或者条数到了上限
            "truncated": !queue.is_empty() || found.len() >= limit,
            "results": found,
            "errors": errors,
        }))
    }

    async fn read_text(&self, args: &Value) -> HubResult<Value> {
        let path = str_arg(args, "path")?;
        let max = uint_arg(args, "maxBytes").map_or(READ_DEFAULT, |n| (n as usize).clamp(1, READ_MAX));
        let item = self.hub.stat(path).await?;
        if item.is_dir {
            return Err(HubError::bad("这是文件夹，请用 list_dir"));
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_str(&format!("bytes=0-{}", max - 1)).expect("Range 头"));
        let response = self.hub.download(&item.path, &headers, false, false).await?;
        // 有的网盘不认 Range、照样回整个文件，读够就断开
        let mut stream = response.into_body().into_data_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| HubError::new(StatusCode::BAD_GATEWAY, format!("读取文件失败：{e}")))?;
            buf.extend_from_slice(&chunk);
            if buf.len() >= max {
                buf.truncate(max);
                break;
            }
        }
        if buf.contains(&0) {
            return Err(HubError::bad("这不像文本文件（含二进制内容），可以用 get_link 获取下载地址"));
        }
        let truncated = item.size.map_or(buf.len() >= max, |size| size > buf.len() as u64);
        Ok(json!({
            "path": item.path,
            "size": item.size,
            "bytesRead": buf.len(),
            "truncated": truncated,
            // 截断处可能切在多字节字符中间，按有损解码
            "content": String::from_utf8_lossy(&buf),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_negotiation() {
        assert_eq!(negotiate(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate(Some("1999-01-01")), VERSIONS[0]);
        assert_eq!(negotiate(None), VERSIONS[0]);
    }

    #[test]
    fn reader_sees_only_read_tools() {
        let reader: Vec<_> = visible_tools(Role::Reader).iter().map(|t| t.name).collect();
        assert!(reader.contains(&"list_dir") && reader.contains(&"search") && reader.contains(&"read_text"));
        for name in ["mkdir", "rename", "move", "copy", "delete", "share", "write_text"] {
            assert!(!reader.contains(&name), "{name}");
        }
        assert_eq!(visible_tools(Role::Admin).len(), tools().len());
    }

    #[test]
    fn tool_schemas_are_objects() {
        let mut names = std::collections::HashSet::new();
        for t in tools() {
            assert!(names.insert(t.name), "重复的工具名 {}", t.name);
            assert_eq!(t.schema["type"], "object", "{}", t.name);
            for key in t.schema["required"].as_array().unwrap() {
                assert!(t.schema["properties"].get(key.as_str().unwrap()).is_some(), "{} 缺少 {key}", t.name);
            }
        }
    }

    #[test]
    fn prompts_render() {
        let mut args = Map::new();
        assert!(render_prompt("organize_folder", &args).is_err());
        args.insert("path".into(), json!("/阿里云盘/下载"));
        let (_, text) = render_prompt("organize_folder", &args).ok().unwrap();
        assert!(text.contains("/阿里云盘/下载") && text.contains("按文件类型"));
        for p in PROMPTS {
            let mut all = Map::new();
            for (key, _, _) in p.args {
                all.insert((*key).into(), json!("x"));
            }
            assert!(render_prompt(p.name, &all).is_ok(), "{}", p.name);
        }
        assert!(render_prompt("nope", &args).is_err());
    }

    #[test]
    fn mcp_is_reachable_with_reader_key() {
        assert!(!super::super::needs_admin(&Method::POST, "/mcp"));
    }
}
