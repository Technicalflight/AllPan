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

export type TransferDirection = "upload" | "download";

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
  confirmDelete: boolean;
  closeAction: CloseAction;
  viewMode: ViewMode;
}

export type AppView =
  | { type: "drive"; driveId: string }
  | { type: "trash"; driveId: string }
  | { type: "transfers" }
  | { type: "settings" }
  | { type: "shareLink" }
  | { type: "hub" }
  | { type: "mcp" }
  | { type: "aggregateSearch"; keyword: string }
  | { type: "aggregateTrash" }
  | { type: "duplicates" };
