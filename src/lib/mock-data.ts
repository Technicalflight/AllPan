// 布局阶段的假数据，接入 Rust 端驱动后删除。
import type { DriveAccount, DriveFile, TransferTask } from "@/types/drive";

const KB = 1024;
const MB = 1024 ** 2;
const GB = 1024 ** 3;

export const mockDrives: DriveAccount[] = [
  { id: "alipan-1", kind: "alipan", name: "阿里云盘", rootFid: "root", used: 312 * GB, total: 1024 * GB },
  { id: "baidu-1", kind: "baidu", name: "百度网盘", rootFid: "/", used: 1640 * GB, total: 2048 * GB },
  { id: "pan115-1", kind: "pan115", name: "115 网盘", rootFid: "0", used: 45 * GB, total: 500 * GB },
  { id: "local", kind: "local", name: "本地磁盘", rootFid: "C:\\", used: 230 * GB, total: 512 * GB },
];

const dir = (fid: string, name: string, time: string): DriveFile => ({
  fid,
  name,
  isDir: true,
  size: null,
  time,
});

const file = (fid: string, name: string, size: number, time: string): DriveFile => ({
  fid,
  name,
  isDir: false,
  size: Math.round(size),
  time,
});

export const initialTree: Record<string, Record<string, DriveFile[]>> = {
  "alipan-1": {
    root: [
      dir("a-docs", "文档", "2026-11-20 10:12"),
      dir("a-photos", "照片", "2026-11-18 21:40"),
      dir("a-videos", "视频", "2026-10-02 09:03"),
      file("a-f1", "项目计划.pdf", 2.4 * MB, "2026-11-25 16:20"),
      file("a-f2", "backup-2026-11.zip", 3.2 * GB, "2026-11-01 02:00"),
      file("a-f3", "config.json", 3 * KB, "2026-11-24 11:05"),
    ],
    "a-docs": [
      dir("a-docs-work", "工作", "2026-11-19 09:30"),
      file("a-d1", "周报.docx", 180 * KB, "2026-11-22 18:00"),
      file("a-d2", "README.md", 4 * KB, "2026-11-15 14:22"),
    ],
    "a-docs-work": [file("a-w1", "合同.pdf", 1.1 * MB, "2026-11-19 09:31")],
    "a-photos": [
      file("a-p1", "IMG_0001.jpg", 4.2 * MB, "2026-11-18 21:40"),
      file("a-p2", "IMG_0002.png", 6.8 * MB, "2026-11-18 21:41"),
    ],
    "a-videos": [file("a-v1", "发布会录像.mp4", 1.8 * GB, "2026-10-02 09:03")],
  },
  "baidu-1": {
    "/": [
      dir("/我的资源", "我的资源", "2026-09-12 20:00"),
      dir("/apps", "apps", "2026-03-01 08:00"),
      file("/数据集.tar.gz", "数据集.tar.gz", 12.6 * GB, "2026-08-30 23:10"),
    ],
    "/我的资源": [
      file("/我的资源/电子书.epub", "电子书.epub", 8.2 * MB, "2026-09-12 20:01"),
      file("/我的资源/音乐.mp3", "音乐.mp3", 9.5 * MB, "2026-09-12 20:02"),
    ],
    "/apps": [],
  },
  "pan115-1": {
    "0": [
      dir("115-1", "下载", "2026-11-10 12:00"),
      file("115-f1", "ubuntu-24.04.iso", 5.8 * GB, "2026-11-10 12:30"),
    ],
    "115-1": [],
  },
  local: {
    "C:\\": [
      dir("C:\\Users", "Users", "2026-11-26 02:00"),
      file("C:\\notes.txt", "notes.txt", 2 * KB, "2026-11-25 22:15"),
    ],
    "C:\\Users": [],
  },
};

export const mockTransfers: TransferTask[] = [
  {
    id: "t1",
    name: "backup-2026-11.zip",
    direction: "download",
    driveId: "alipan-1",
    size: 3.2 * GB,
    transferred: 1.1 * GB,
    speed: 0,
    status: "running",
  },
  {
    id: "t2",
    name: "发布会录像.mp4",
    direction: "upload",
    driveId: "alipan-1",
    size: 1.8 * GB,
    transferred: 0.6 * GB,
    speed: 0,
    status: "running",
  },
  {
    id: "t3",
    name: "数据集.tar.gz",
    direction: "download",
    driveId: "baidu-1",
    size: 12.6 * GB,
    transferred: 4.3 * GB,
    speed: 0,
    status: "paused",
  },
  {
    id: "t4",
    name: "ubuntu-24.04.iso",
    direction: "download",
    driveId: "pan115-1",
    size: 5.8 * GB,
    transferred: 1.7 * GB,
    speed: 0,
    status: "failed",
  },
  {
    id: "t5",
    name: "项目计划.pdf",
    direction: "upload",
    driveId: "pan115-1",
    size: 2.4 * MB,
    transferred: 2.4 * MB,
    speed: 0,
    status: "done",
  },
];
