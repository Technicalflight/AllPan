// 与 fundrive 的 DriveFile 对齐：fid 是驱动自定义的不透明标识，
// 阿里云盘是 file_id、百度是完整路径、本地是绝对路径。
export interface DriveFile {
  fid: string;
  name: string;
  isDir: boolean;
  size: number | null;
  time: string | null;
}

export type DriveKind = "alipan" | "baidu" | "pan115" | "pan123" | "quark" | "uc" | "lanzou" | "lanzouclassic" | "xunlei" | "c139" | "guangya" | "tianyi" | "onedrive" | "gdrive" | "dropbox" | "box" | "baiduopen" | "webdav" | "local";

export interface DriveAccount {
  id: string;
  kind: DriveKind;
  name: string;
  rootFid: string;
  used: number;
  total: number;
}

export type TransferDirection = "upload" | "download" | "cross";

export type TransferStatus = "waiting" | "running" | "paused" | "done" | "failed";

export interface TransferTask {
  id: string;
  name: string;
  direction: TransferDirection;
  driveId: string;
  size: number;
  transferred: number;
  speed: number;
  status: TransferStatus;
  /** 下载为保存路径，上传为本地源文件 */
  path?: string;
  /** 上传的目标目录，完成后据此刷新 */
  parentFid?: string;
  /** 跨盘转存的源网盘名，展示「从 XX 盘」徽标 */
  sourceName?: string;
  /** 上传前正在计算校验值（用于秒传），此时 transferred 是已校验的字节数 */
  hashing?: boolean;
  /** 失败原因 */
  error?: string;
  /** 完成时间 "YYYY-MM-DD HH:mm"；旧记录没有 */
  finishedAt?: string;
}

export type ViewMode = "list" | "grid";

/** 点窗口关闭按钮时：每次询问、隐藏到托盘后台运行、直接退出 */
export type CloseAction = "ask" | "tray" | "exit";

export interface AppSettings {
  downloadDir: string;
  maxConcurrent: number;
  /** 每个文件的下载连接数 */
  connections: number;
  /** 全局下载限速，KB/s，0 表示不限速 */
  speedLimit: number;
  /** 限速时段：在时段内用 windowSpeed 限速（如夜间限速），其余时间用 speedLimit */
  speedWindow: { enabled: boolean; start: string; end: string; kbPerSec: number };
  /** 传输完成或失败时发系统通知（窗口在前台时不发） */
  notify: boolean;
  /** 剪贴板里识别到网盘链接/口令时弹「去转存」引导 */
  clipboardWatch: boolean;
  confirmDelete: boolean;
  closeAction: CloseAction;
  viewMode: ViewMode;
  /** 主题色预设 id（blue 为默认主题蓝） */
  accent: string;
  /** 列表密度：紧凑整体缩小字号 */
  density: "comfortable" | "compact";
  /** 传输完成/失败时 POST 的 webhook 地址（wpush.cn / Server酱等）；空 = 关闭 */
  webhookUrl: string;
}

export type AppView =
  | { type: "drive"; driveId: string }
  | { type: "trash"; driveId: string }
  | { type: "transfers" }
  | { type: "settings" }
  | { type: "shareLink"; text?: string }
  | { type: "shareCenter" }
  | { type: "hub" }
  | { type: "mcp" }
  | { type: "aggregateSearch"; keyword: string }
  | { type: "aggregateTrash" }
  | { type: "duplicates" }
  | { type: "space" }
  | { type: "sync" };

/** 目录同步方向 */
export type SyncDirection = "upload" | "download" | "twoWay";
/** 双向冲突策略 */
export type SyncConflict = "newerWins" | "keepBoth";

/** 空间分析：大文件榜的一项 */
export interface SpaceFile {
  fid: string;
  name: string;
  size: number;
}

/** 空间分析：类型分布的一项 */
export interface SpaceType {
  label: string;
  size: number;
  count: number;
}

export interface SpaceBucket {
  driveId: string;
  driveName: string;
  kindLabel: string;
  totalSize: number;
  fileCount: number;
  types: SpaceType[];
  top: SpaceFile[];
  error?: string;
}

export interface AggregatedSpace {
  drives: SpaceBucket[];
}

export interface SyncCounts {
  uploaded: number;
  downloaded: number;
  deletedRemote: number;
  deletedLocal: number;
  failed: number;
}

export interface SyncTask {
  id: string;
  name: string;
  driveId: string;
  remoteFid: string;
  localDir: string;
  direction: SyncDirection;
  mirror: boolean;
  conflict: SyncConflict;
  /** 定时间隔（分钟）；0 = 仅手动 */
  intervalMin: number;
  enabled: boolean;
  lastRun: number;
  lastResult: string | null;
  lastCounts: SyncCounts | null;
}

export interface SyncProgress {
  taskId: string;
  taskName: string;
  phase: "scan" | "plan" | "upload" | "download" | "delete" | "done" | "error";
  message: string;
  counts: SyncCounts | null;
}

/** 分享中心：我创建的一条分享 */
export interface ShareRecord {
  shareId: string;
  title: string;
  url: string;
  created: string | null;
  expireDays: number | null;
  password: string | null;
}

export interface MySharesBucket {
  driveId: string;
  driveName: string;
  kindLabel: string;
  kind: DriveKind;
  supported: boolean;
  records: ShareRecord[];
  error: string | null;
}

export interface AggregatedShares {
  buckets: MySharesBucket[];
}
