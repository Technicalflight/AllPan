// Rust 端命令的类型化封装，命令定义见 src-tauri/src/commands.rs。
import { convertFileSrc, invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AggregatedShares,
  AggregatedSpace,
  DriveAccount,
  DriveFile,
  DriveKind,
  SyncProgress,
  SyncTask,
  TransferTask,
} from "@/types/drive";

/** Rust 端 AppError 序列化为 `{ code, message }`，见 src-tauri/src/error.rs */
export class ApiError extends Error {
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.name = "ApiError";
    this.code = code;
  }
}

function toApiError(e: unknown): ApiError {
  if (typeof e === "object" && e !== null && "code" in e && "message" in e) {
    return new ApiError(String(e.code), String(e.message));
  }
  return new ApiError("internal", e instanceof Error ? e.message : String(e));
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  // 用浏览器打开 Vite 页面预览时没有 Rust 端
  if (!isTauri()) throw new ApiError("unsupported", "请在 AllPan 桌面应用中使用");
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    const err = toApiError(e);
    console.error(`[allpan] ${cmd} 失败`, err.code, err.message);
    // 操作报登录失效时对该盘立即探活（monitor.rs），真失效的账号几秒内自动移除；
    // 探活自身报错不再递归触发
    if (err.code === "auth" && cmd !== "probe_account" && typeof args?.driveId === "string") {
      scheduleAuthProbe(args.driveId);
    }
    throw err;
  }
}

/** 账号健康探活（monitor.rs）：连续两次登录态失败的账号后端会自动移除并广播事件 */
export const probeAccount = (driveId: string) => call<boolean>("probe_account", { driveId });

// 同一盘的并行请求可能同时报 auth，防抖合并成一次探活
const authProbeTimers = new Map<string, ReturnType<typeof setTimeout>>();
function scheduleAuthProbe(driveId: string) {
  const existing = authProbeTimers.get(driveId);
  if (existing) clearTimeout(existing);
  authProbeTimers.set(
    driveId,
    setTimeout(() => {
      authProbeTimers.delete(driveId);
      void probeAccount(driveId).catch(() => {});
    }, 4000),
  );
}

export function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export interface ShareOptions {
  /** null 表示永久有效 */
  expireDays: number | null;
  /** 4 位字母或数字；null 表示不设提取码 */
  password: string | null;
}

export interface ShareLink {
  url: string;
  password: string | null;
  /** 本地时间 "YYYY-MM-DD HH:mm"；null 表示永久有效 */
  expiresAt: string | null;
  /** 非致命提示（如 115 的有效期档位设置失败） */
  warning?: string;
}

export interface TextPreview {
  text: string;
  /** 文件较大，只返回了开头 */
  truncated: boolean;
}

/** 图片、音视频、PDF 的预览地址，由 Rust 端的 allpan:// 协议转发网盘内容（支持 Range） */
export function previewUrl(driveId: string, fid: string, ext: string): string {
  return `${convertFileSrc(`${driveId}/${fid}`, "allpan")}?ext=${encodeURIComponent(ext)}`;
}

export interface ParsedShare {
  kind: DriveKind;
  /** 百度网盘是 surl，阿里云盘是 share_id */
  shareId: string;
  /** 从链接或分享文案里识别出的提取码 */
  password: string | null;
}

export interface OpenedShare {
  title: string;
  /** 分享访问凭据，原样传回后端 */
  session: string;
  /** 分享根目录的 fid */
  root: string;
}

export interface QrSession {
  t: number;
  ck: string;
  /** 二维码 SVG 文本 */
  svg: string;
}

/** 115/百度/夸克的扫码会话：图片 data URI + 轮询时要回传的状态 */
export interface SearchHit {
  driveId: string;
  driveName: string;
  kindLabel: string;
  file: DriveFile;
}

export interface DriveFailure {
  driveId: string;
  driveName: string;
  message: string;
}

export interface AggregatedSearch {
  hits: SearchHit[];
  failed: DriveFailure[];
  searched: number;
}

export interface TrashBucket {
  driveId: string;
  driveName: string;
  kindLabel: string;
  supported: boolean;
  items: DriveFile[];
  error: string | null;
}

/** 聚合回收站结果：带采集时刻，前端据此显示数据年龄 */
export interface TrashAllResult {
  buckets: TrashBucket[];
  /** 数据采集时刻（Unix 毫秒） */
  fetchedAt: number;
}

export interface DuplicateFile {
  driveId: string;
  driveName: string;
  fid: string;
  name: string;
  size: number;
  time: string | null;
}

export interface DuplicateGroup {
  key: string;
  files: DuplicateFile[];
}

export interface DuplicatesReport {
  groups: DuplicateGroup[];
  scanned: number;
  failed: DriveFailure[];
}

export interface WebQrSession {
  image: string;
  /** 轮询状态所需信息，原样传回后端 */
  state: unknown;
}

/** confirmed 时后端已经用扫码得到的凭据添加好账号 */
export type QrPoll =
  | { status: "waiting" | "scanned" | "expired" | "canceled" }
  | { status: "confirmed"; drive: DriveAccount };

/** 集中盘往根目录写文件时挑网盘的策略，见 src-tauri/src/hub/mod.rs */
export type HubStrategy = "mostFree" | "roundRobin" | "weighted" | "primary";

export interface HubMember {
  driveId: string;
  enabled: boolean;
  /** 根目录里显示的文件夹名，空则用网盘名称 */
  alias: string;
  /** 0 到 100，0 表示不参与自动分配 */
  weight: number;
}

export interface HubConfig {
  autoStart: boolean;
  bind: string;
  port: number;
  /** 是否接受只读密钥；关掉后只有管理员密钥能用 */
  readerEnabled: boolean;
  strategy: HubStrategy;
  /** 所有已登录网盘都加入，members 只提供别名、权重和顺序 */
  includeAll: boolean;
  members: HubMember[];
}

/** admin：所有操作；reader：只能浏览和下载 */
export type HubRole = "admin" | "reader";

/** 存在系统凭据管理器里，不在配置文件中 */
export interface HubKeys {
  adminKey: string;
  readerKey: string;
}

/** 集中盘内置 MCP 服务的工具、提示词和资源，见 src-tauri/src/hub/mcp.rs */
export interface McpCatalog {
  protocolVersion: string;
  tools: { name: string; title: string; description: string; admin: boolean; destructive: boolean }[];
  prompts: { name: string; title: string; description: string }[];
  resources: { uri: string; title: string; description: string }[];
}

export interface HubStatus {
  running: boolean;
  urls: string[];
  error: string | null;
}

/** 从本机 Chrome / Edge 找到的候选网盘账号；source=cookie 时 cookie 是完整的请求头值 */
export interface BrowserCookieEntry {
  browser: string;
  profile: string;
  kind: DriveKind;
  /** "cookie" = 网站登录 Cookie；"token" = localStorage 里的刷新令牌 */
  source: "cookie" | "token";
  /** Cookie 条目的完整请求头值；令牌条目为空 */
  cookie: string;
  names: string[];
  /** 添加账号用的凭据：Cookie 条目是 {cookie}，令牌条目是 {refreshToken, ...} */
  credentials: Record<string, string>;
  /** 新版应用级加密、解不开而跳过的条数 */
  undecryptable: number;
}

export interface BrowserImportScan {
  entries: BrowserCookieEntry[];
  /** 浏览器层面的问题（没装、数据库占用、密钥读不出） */
  notes: string[];
  /** 正在运行、锁着 Cookie 数据库的浏览器（Chrome / Edge），需要先关闭再重新扫描 */
  busy: string[];
}

export const api = {
  hubConfig: () => call<HubConfig>("hub_config"),
  hubSave: (config: HubConfig) => call<HubConfig>("hub_save", { config }),
  hubKeys: () => call<HubKeys>("hub_keys"),
  hubResetKey: (role: HubRole) => call<HubKeys>("hub_reset_key", { role }),
  hubStart: () => call<HubStatus>("hub_start"),
  hubStop: () => call<HubStatus>("hub_stop"),
  hubStatus: () => call<HubStatus>("hub_status"),
  hubMcpCatalog: () => call<McpCatalog>("hub_mcp_catalog"),
  /** 网盘官网图标的 data URL，后端抓取并缓存 */
  driveIcon: (kind: DriveKind) => call<string>("drive_icon", { kind }),
  listDrives: () => call<DriveAccount[]>("list_drives"),
  addDrive: (kind: DriveKind, name: string, credentials: Record<string, string>) =>
    call<DriveAccount>("add_drive", { kind, name, credentials }),
  /** 从本机 Chrome / Edge 的登录 Cookie 里找网盘账号 */
  browserImportScan: () => call<BrowserImportScan>("browser_import_scan"),
  /** 关闭占着 Cookie 数据库的浏览器（先温和关窗，超时再强杀），关完重新扫描 */
  browserImportCloseBrowser: (browser: string) => call<boolean>("browser_import_close_browser", { browser }),
  alipanQrStart: () => call<QrSession>("alipan_qr_start"),
  alipanQrPoll: (t: number, ck: string, name: string) => call<QrPoll>("alipan_qr_poll", { t, ck, name }),
  /** 115/百度/夸克的扫码登录 */
  qrStart: (kind: DriveKind) => call<WebQrSession>("qr_start", { kind }),
  /** OAuth 浏览器授权登录：先打开浏览器授权页，再轮询 oauth_poll 等回调 */
  oauthStart: (kind: DriveKind, extra?: Record<string, string>) =>
    call<unknown>("oauth_start", { kind, extra: extra ?? null }),
  oauthPoll: (kind: DriveKind, name: string) => call<QrPoll>("oauth_poll", { kind, name }),
  qrPoll: (kind: DriveKind, state: unknown, name: string) => call<QrPoll>("qr_poll", { kind, state, name }),
  /** 手机验证码登录；发码返回的会话在确认时原样传回 */
  smsSend: (kind: DriveKind, mobile: string, captcha?: string) =>
    call<unknown>("sms_send", { kind, mobile, captcha: captcha ?? null }),
  smsVerify: (kind: DriveKind, state: unknown, code: string, name: string) =>
    call<QrPoll>("sms_verify", { kind, state, code, name }),
  removeDrive: (driveId: string) => call<void>("remove_drive", { driveId }),
  refreshQuota: (driveId: string) => call<DriveAccount>("refresh_quota", { driveId }),
  listFiles: (driveId: string, fid: string) => call<DriveFile[]>("list_files", { driveId, fid }),
  /** 按文件名搜索整个网盘；不支持的网盘会报“暂未支持” */
  searchFiles: (driveId: string, keyword: string) => call<DriveFile[]>("search_files", { driveId, keyword }),
  searchAll: (keyword: string, force = false) =>
    call<AggregatedSearch>("search_all", { keyword, force }),
  trashAll: (force: boolean) => call<TrashAllResult>("trash_all", { force }),
  duplicatesAll: (force = false) => call<DuplicatesReport>("duplicates_all", { force }),
  /** 空间分析（容量中心）：各盘类型分布 + 大文件榜，与重复清理共用树缓存 */
  spaceAll: (force = false) => call<AggregatedSpace>("space_all", { force }),
  /** 分享中心：各网盘「我创建的分享」聚合 */
  mySharesAll: (force = false) => call<AggregatedShares>("shares_all", { force }),
  cancelShare: (driveId: string, shareIds: string[]) => call<void>("cancel_share", { driveId, shareIds }),
  /** 目录同步与备份 */
  syncList: () => call<SyncTask[]>("sync_list"),
  syncSave: (task: SyncTask) => call<SyncTask>("sync_save", { task }),
  syncRemove: (id: string) => call<void>("sync_remove", { id }),
  syncRunNow: (id: string) => call<boolean>("sync_run_now", { id }),
  /** 传输事件推送地址（webhook） */
  setWebhook: (url: string) => call<void>("set_webhook", { url }),
  /** 剪贴板分享识别开关（clipboard_watch.rs） */
  setClipboardWatch: (enabled: boolean) => call<void>("set_clipboard_watch", { enabled }),
  createFolder: (driveId: string, parentFid: string, name: string) =>
    call<DriveFile>("create_folder", { driveId, parentFid, name }),
  renameFile: (driveId: string, fid: string, name: string) => call<void>("rename_file", { driveId, fid, name }),
  deleteFiles: (driveId: string, fids: string[]) => call<void>("delete_files", { driveId, fids }),
  previewText: (driveId: string, fid: string) => call<TextPreview>("preview_text", { driveId, fid }),
  shareFiles: (driveId: string, fids: string[], options: ShareOptions) =>
    call<ShareLink>("share_files", { driveId, fids, options }),
  /** 识别不出时返回 null */
  parseShareLink: (text: string) => call<ParsedShare | null>("parse_share_link", { text }),
  openShare: (driveId: string, shareId: string, password: string | null) =>
    call<OpenedShare>("open_share", { driveId, shareId, password }),
  listShare: (driveId: string, session: string, dir: string) =>
    call<DriveFile[]>("list_share", { driveId, session, dir }),
  saveShare: (driveId: string, session: string, fids: string[], targetFid: string) =>
    call<void>("save_share", { driveId, session, fids, targetFid }),
  moveFiles: (driveId: string, fids: string[], targetFid: string) =>
    call<void>("move_files", { driveId, fids, targetFid }),
  copyFiles: (driveId: string, fids: string[], targetFid: string) =>
    call<void>("copy_files", { driveId, fids, targetFid }),
  /** 跨盘转存：A 盘文件/文件夹复制到 B 盘（下载到本地暂存再上传，任务进传输列表） */
  addCrossTransfer: (sourceDriveId: string, targetDriveId: string, targetParentFid: string, files: DriveFile[]) =>
    call<TransferTask[]>("start_cross_transfer", { sourceDriveId, targetDriveId, targetParentFid, files }),
  /** 回收站里的文件，time 是删除时间 */
  listTrash: (driveId: string) => call<DriveFile[]>("list_trash", { driveId }),
  restoreFiles: (driveId: string, fids: string[]) => call<void>("restore_files", { driveId, fids }),
  deleteForever: (driveId: string, fids: string[]) => call<void>("delete_forever", { driveId, fids }),
  emptyTrash: (driveId: string) => call<void>("empty_trash", { driveId }),
  /** 百度风控短信验证：读取绑定手机（passport getapi）→ 发送验证码 → 校验 */
  baiduVerifySmsInfo: (driveId: string) => call<string>("baidu_verify_sms_info", { driveId }),
  baiduVerifySmsSend: (driveId: string) => call<void>("baidu_verify_sms_send", { driveId }),
  baiduVerifySmsCheck: (driveId: string, code: string) => call<void>("baidu_verify_sms_check", { driveId, code }),
  listTransfers: () => call<TransferTask[]>("list_transfers"),
  /** dir 为空时保存到系统下载目录；文件夹由后端递归展开；share 是分享会话（下载别人分享的文件） */
  startDownload: (driveId: string, files: DriveFile[], dir: string, share?: string) =>
    call<TransferTask[]>("start_download", {
      driveId,
      files: files.map(({ fid, name, isDir, size }) => ({ fid, name, isDir, size })),
      dir: dir.trim() || null,
      share: share ?? null,
    }),
  /** paths 是本地文件或文件夹的绝对路径；文件夹由后端递归展开 */
  startUpload: (driveId: string, parentFid: string, paths: string[]) =>
    call<TransferTask[]>("start_upload", { driveId, parentFid, paths }),
  toggleTransfer: (id: string) => call<void>("toggle_transfer", { id }),
  pauseAll: () => call<void>("pause_all"),
  resumeAll: () => call<void>("resume_all"),
  removeTransfer: (id: string) => call<void>("remove_transfer", { id }),
  clearDone: () => call<void>("clear_done"),
  /** 用系统默认程序打开下载完成的文件 */
  openTransferFile: (id: string) => call<void>("open_transfer_file", { id }),
  setMaxConcurrent: (n: number) => call<void>("set_max_concurrent", { n }),
  setConnections: (n: number) => call<void>("set_connections", { n }),
  /** KB/s，0 表示不限速 */
  setSpeedLimit: (kb: number) => call<void>("set_speed_limit", { kb }),
  setSpeedWindow: (enabled: boolean, start: string, end: string, kb: number) =>
    call<void>("set_speed_window", { enabled, start, end, kb }),
  notify: (title: string, body: string) => call<void>("notify", { title, body }),
};

/** 后端推送的传输状态和进度，见 src-tauri/src/transfer.rs */
export function onTransferUpdate(handler: (task: TransferTask) => void): Promise<UnlistenFn> {
  if (!isTauri()) return Promise.resolve(() => {});
  return listen<TransferTask>("transfer://update", (e) => handler(e.payload));
}

/** 目录同步任务的进度事件，见 src-tauri/src/sync.rs */
export function onSyncProgress(handler: (progress: SyncProgress) => void): Promise<UnlistenFn> {
  if (!isTauri()) return Promise.resolve(() => {});
  return listen<SyncProgress>("sync://progress", (e) => handler(e.payload));
}

/** 账号被健康监听自动移除（登录失效连续两击），见 src-tauri/src/monitor.rs */
export interface AccountRemovedEvent {
  driveId: string;
  name: string;
  reason: string;
}

export function onAccountRemoved(handler: (event: AccountRemovedEvent) => void): Promise<UnlistenFn> {
  if (!isTauri()) return Promise.resolve(() => {});
  return listen<AccountRemovedEvent>("account://removed", (e) => handler(e.payload));
}

/** 剪贴板里识别到网盘链接/口令（clipboard_watch.rs） */
export interface ClipboardShareEvent {
  label: string;
  text: string;
}

export function onClipboardShare(handler: (event: ClipboardShareEvent) => void): Promise<UnlistenFn> {
  if (!isTauri()) return Promise.resolve(() => {});
  return listen<ClipboardShareEvent>("clipboard://share", (e) => handler(e.payload));
}
