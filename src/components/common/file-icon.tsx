import {
  Cloud,
  File,
  FileArchive,
  FileCode,
  FileImage,
  FileMusic,
  FileText,
  FileVideo,
  Folder,
  HardDrive,
  type LucideIcon,
  type LucideProps,
  Server,
} from "lucide-react";
import { useState } from "react";
import { useDriveIcon } from "@/hooks/use-drive-icon";
import { cn } from "@/lib/utils";
import type { DriveFile, DriveKind } from "@/types/drive";

export type FileCategory = "folder" | "image" | "video" | "audio" | "document" | "archive" | "code" | "other";

type FileLike = Pick<DriveFile, "name" | "isDir">;

const CATEGORY_EXTS: Record<Exclude<FileCategory, "folder" | "other">, string[]> = {
  image: ["jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "heic"],
  video: ["mp4", "mkv", "mov", "avi", "webm", "flv"],
  audio: ["mp3", "flac", "wav", "aac", "ogg", "m4a"],
  document: ["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "epub"],
  archive: ["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso"],
  code: ["json", "js", "ts", "tsx", "py", "rs", "go", "java", "c", "cpp", "html", "css", "yaml", "yml", "toml"],
};

const EXT_CATEGORY = new Map<string, FileCategory>(
  Object.entries(CATEGORY_EXTS).flatMap(([category, exts]) =>
    exts.map((ext): [string, FileCategory] => [ext, category as FileCategory]),
  ),
);

/** className 是图标颜色，tile 是图标底块的浅色背景 */
const CATEGORY_INFO: Record<FileCategory, { icon: LucideIcon; label: string; className: string; tile: string }> = {
  folder: { icon: Folder, label: "文件夹", className: "text-amber-500 fill-amber-400/30", tile: "bg-amber-500/12" },
  image: { icon: FileImage, label: "图片", className: "text-emerald-500", tile: "bg-emerald-500/12" },
  video: { icon: FileVideo, label: "视频", className: "text-violet-500", tile: "bg-violet-500/12" },
  audio: { icon: FileMusic, label: "音频", className: "text-pink-500", tile: "bg-pink-500/12" },
  document: { icon: FileText, label: "文档", className: "text-sky-500", tile: "bg-sky-500/12" },
  archive: { icon: FileArchive, label: "压缩包", className: "text-orange-500", tile: "bg-orange-500/12" },
  code: { icon: FileCode, label: "代码", className: "text-slate-500 dark:text-slate-400", tile: "bg-slate-500/12" },
  other: { icon: File, label: "文件", className: "text-muted-foreground", tile: "bg-muted" },
};

export function fileExtension(name: string): string {
  const dot = name.lastIndexOf(".");
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
}

/** 按类型筛选时的选项顺序，标签和图标一致 */
export const FILE_CATEGORIES: { value: FileCategory; label: string; icon: LucideIcon }[] = (
  ["folder", "image", "video", "audio", "document", "archive", "code", "other"] as const
).map((value) => ({
  value,
  label: value === "other" ? "其他" : CATEGORY_INFO[value].label,
  icon: CATEGORY_INFO[value].icon,
}));

export function getFileCategory(file: FileLike): FileCategory {
  if (file.isDir) return "folder";
  return EXT_CATEGORY.get(fileExtension(file.name)) ?? "other";
}

export function fileTypeLabel(file: FileLike): string {
  const category = getFileCategory(file);
  const ext = fileExtension(file.name);
  const label = CATEGORY_INFO[category].label;
  return category !== "folder" && ext ? `${label} · ${ext.toUpperCase()}` : label;
}

export function FileIcon({ file, className, ...props }: { file: FileLike } & LucideProps) {
  const info = CATEGORY_INFO[getFileCategory(file)];
  return <info.icon className={cn(info.className, className)} {...props} />;
}

const TILE_SIZES = {
  sm: "size-7 rounded-md [&>svg]:size-4",
  md: "size-9 rounded-lg [&>svg]:size-[18px]",
  lg: "size-16 rounded-2xl [&>svg]:size-8",
} as const;

/** 放在浅色底块里的文件图标，列表、网格、传输等处统一使用 */
export function FileTile({
  file,
  size = "sm",
  className,
}: {
  file: FileLike;
  size?: keyof typeof TILE_SIZES;
  className?: string;
}) {
  const info = CATEGORY_INFO[getFileCategory(file)];
  return (
    <span className={cn("inline-flex shrink-0 items-center justify-center", info.tile, TILE_SIZES[size], className)}>
      <info.icon className={info.className} strokeWidth={size === "lg" ? 1.5 : 2} />
    </span>
  );
}

/** 各网盘的品牌色，用于图标底块 */
const DRIVE_TINT: Record<DriveKind, string> = {
  alipan: "from-orange-400 to-rose-500",
  baidu: "from-sky-400 to-blue-600",
  pan115: "from-blue-400 to-indigo-600",
  quark: "from-indigo-400 to-violet-600",
  uc: "from-orange-400 to-amber-500",
  pan123: "from-cyan-400 to-sky-600",
  lanzou: "from-teal-400 to-emerald-600",
  lanzouclassic: "from-sky-400 to-teal-500",
  xunlei: "from-blue-500 to-cyan-500",
  c139: "from-sky-400 to-blue-500",
  guangya: "from-amber-400 to-orange-500",
  tianyi: "from-cyan-500 to-blue-600",
  onedrive: "from-blue-400 to-sky-600",
  gdrive: "from-green-400 to-yellow-500",
  dropbox: "from-blue-400 to-indigo-500",
  box: "from-sky-400 to-blue-600",
  baiduopen: "from-blue-500 to-sky-400",
  webdav: "from-emerald-400 to-teal-600",
  local: "from-slate-400 to-slate-600",
};

/**
 * 网盘卡片的装饰背景：一道倾斜的品牌色光带，加上放大、旋转、模糊后的官网图标。
 * 放在 `relative isolate overflow-hidden` 的容器里，自身在最底层且不接收鼠标事件。
 */
export function DriveBackdrop({ kind, className }: { kind: DriveKind; className?: string }) {
  const src = useDriveIcon(kind);
  return (
    // 用遮罩让左侧渐隐，保证文字清晰，同时不盖住按钮本身的悬停、选中底色
    <span
      aria-hidden
      className={cn(
        "pointer-events-none absolute inset-0 -z-10 overflow-hidden [mask-image:linear-gradient(to_right,transparent_25%,black_80%)]",
        className,
      )}
    >
      <span
        className={cn(
          "absolute -inset-y-3 right-[-15%] w-3/5 -skew-x-[24deg] bg-linear-to-br opacity-[0.16] blur-lg transition-opacity duration-300 group-hover/drive:opacity-25 dark:opacity-25 dark:group-hover/drive:opacity-35",
          DRIVE_TINT[kind],
        )}
      />
      {src && (
        <img
          src={src}
          alt=""
          draggable={false}
          className="absolute top-1/2 right-1 size-14 -translate-y-1/2 -rotate-[22deg] object-contain opacity-30 blur-[6px] saturate-150 transition-[opacity,rotate] duration-300 group-hover/drive:-rotate-[14deg] group-hover/drive:opacity-45 dark:opacity-25"
        />
      )}
    </span>
  );
}

/** 优先显示从网盘官网取到的图标，取不到时用品牌色底块加内置图标 */
export function DriveIcon({ kind, className }: { kind: DriveKind; className?: string }) {
  const src = useDriveIcon(kind);
  // 记下加载失败的图标，避免反复尝试同一张坏图
  const [broken, setBroken] = useState<string | null>(null);
  if (src && broken !== src) {
    return (
      <img
        src={src}
        alt=""
        draggable={false}
        onError={() => setBroken(src)}
        className={cn("inline-block size-4 shrink-0 rounded-[22%] object-contain", className)}
      />
    );
  }
  const Icon = kind === "local" ? HardDrive : kind === "webdav" ? Server : Cloud;
  return (
    <span
      className={cn(
        "inline-flex size-4 shrink-0 items-center justify-center rounded-[28%] bg-linear-to-br text-white shadow-sm",
        DRIVE_TINT[kind],
        className,
      )}
    >
      {/* 侧边栏按钮会把所有 svg 设为 size-4，这里用 ! 保持相对底块的比例 */}
      <Icon className="size-[62%]! stroke-[2.5]" />
    </span>
  );
}
