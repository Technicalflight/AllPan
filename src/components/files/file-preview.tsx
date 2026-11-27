import { useEffect, useState } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { Download, Loader2, Pencil, Trash2 } from "lucide-react";
import { FileIcon, fileExtension, fileTypeLabel } from "@/components/common/file-icon";
import { MediaPlayer } from "@/components/files/media-player";
import { Button } from "@/components/ui/button";
import { Sheet, SheetContent, SheetDescription, SheetFooter, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { api, errorMessage, previewUrl, type TextPreview } from "@/lib/api";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";
import type { DriveFile } from "@/types/drive";

type PreviewKind = "image" | "video" | "audio" | "pdf" | "text";

// 只列 WebView2 能直接显示或播放的格式；heic、avi、flv 等不在其中
const KIND_EXTS: Record<PreviewKind, string[]> = {
  image: ["jpg", "jpeg", "png", "gif", "webp", "bmp", "svg"],
  video: ["mp4", "m4v", "mov", "webm", "mkv"],
  audio: ["mp3", "flac", "wav", "aac", "ogg", "m4a"],
  pdf: ["pdf"],
  text: [
    "txt", "md", "log", "csv", "ini", "conf", "xml", "json", "js", "ts", "tsx", "jsx", "py", "rs", "go",
    "java", "c", "h", "cpp", "cs", "html", "css", "yaml", "yml", "toml", "sh", "bat", "ps1", "sql",
  ],
};

const EXT_KIND = new Map(
  Object.entries(KIND_EXTS).flatMap(([kind, exts]) => exts.map((ext) => [ext, kind as PreviewKind] as const)),
);

/** 图片和 PDF 需要整个读进来，太大的不预览；与 src-tauri/src/preview.rs 的 FULL_LIMIT 一致 */
const FULL_LIMIT = 64 * 1024 ** 2;

interface FilePreviewProps {
  driveId: string;
  file: DriveFile | null;
  location: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onDownload: (file: DriveFile) => void;
  onRename: (file: DriveFile) => void;
  onDelete: (file: DriveFile) => void;
}

export function FilePreview({
  driveId,
  file,
  location,
  open,
  onOpenChange,
  onDownload,
  onRename,
  onDelete,
}: FilePreviewProps) {
  const kind = file ? EXT_KIND.get(fileExtension(file.name)) : undefined;
  // 媒体和 PDF 需要更大的面板
  const wide = kind === "video" || kind === "pdf" || kind === "text";

  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent
        className={cn(
          "gap-0 data-[side=right]:top-(--titlebar-height) data-[side=right]:h-auto",
          wide ? "sm:max-w-2xl" : "sm:max-w-md",
        )}
      >
        {file && (
          <>
            <SheetHeader className="border-b">
              <SheetTitle className="pr-8 break-all">{file.name}</SheetTitle>
              <SheetDescription>{fileTypeLabel(file)}</SheetDescription>
            </SheetHeader>

            <div className="flex min-h-0 flex-1 flex-col gap-6 overflow-y-auto p-4">
              {/* 只在打开时加载，关闭动画期间也卸载媒体，停止播放 */}
              {open && <PreviewArea key={`${driveId}:${file.fid}`} driveId={driveId} file={file} kind={kind} />}

              <dl className="grid grid-cols-[5rem_1fr] gap-x-4 gap-y-2.5 text-sm">
                <dt className="text-muted-foreground">类型</dt>
                <dd>{fileTypeLabel(file)}</dd>
                <dt className="text-muted-foreground">大小</dt>
                <dd className="tabular-nums">
                  {formatSize(file.size)}
                  {file.size != null && file.size >= 1024 && (
                    <span className="text-muted-foreground">（{file.size.toLocaleString()} 字节）</span>
                  )}
                </dd>
                <dt className="text-muted-foreground">修改时间</dt>
                <dd className="tabular-nums">{file.time ?? "—"}</dd>
                <dt className="text-muted-foreground">位置</dt>
                <dd className="break-all">{location}</dd>
                <dt className="text-muted-foreground">文件 ID</dt>
                <dd className="font-mono text-xs break-all text-muted-foreground">{file.fid}</dd>
              </dl>
            </div>

            <SheetFooter className="flex-row border-t">
              <Button className="flex-1" onClick={() => onDownload(file)}>
                <Download />
                下载
              </Button>
              <Button variant="outline" onClick={() => onRename(file)}>
                <Pencil />
                重命名
              </Button>
              <Button variant="outline" className="text-destructive" onClick={() => onDelete(file)}>
                <Trash2 />
                删除
              </Button>
            </SheetFooter>
          </>
        )}
      </SheetContent>
    </Sheet>
  );
}

function PreviewArea({ driveId, file, kind }: { driveId: string; file: DriveFile; kind: PreviewKind | undefined }) {
  const [failed, setFailed] = useState(false);
  const [loaded, setLoaded] = useState(false);

  if (!kind) return <Placeholder file={file} message="该类型文件暂不支持预览，可下载后查看" />;
  if (!isTauri()) return <Placeholder file={file} message="请在 AllPan 桌面应用中预览" />;
  if ((kind === "image" || kind === "pdf") && (file.size ?? 0) > FULL_LIMIT) {
    return <Placeholder file={file} message="文件太大，请下载后查看" />;
  }
  if (kind === "text") return <TextArea driveId={driveId} file={file} />;
  if (failed) {
    return (
      <Placeholder
        file={file}
        message={kind === "image" ? "图片加载失败" : "无法播放：格式不受支持或加载失败，可下载后查看"}
      />
    );
  }

  const src = previewUrl(driveId, file.fid, fileExtension(file.name));
  const onError = () => setFailed(true);
  switch (kind) {
    case "image":
      return (
        <div className="relative flex min-h-48 items-center justify-center overflow-hidden rounded-lg border bg-muted/40">
          {!loaded && <Spinner />}
          <img
            src={src}
            alt={file.name}
            className={cn("max-h-[60vh] max-w-full object-contain", !loaded && "invisible absolute")}
            onLoad={() => setLoaded(true)}
            onError={onError}
          />
        </div>
      );
    case "video":
      return <MediaPlayer kind="video" src={src} onError={onError} />;
    case "audio":
      return (
        <MediaPlayer kind="audio" src={src} onError={onError}>
          <FileIcon file={file} className="size-14" strokeWidth={1.25} />
        </MediaPlayer>
      );
    case "pdf":
      return <iframe src={src} title={file.name} className="h-[65vh] w-full rounded-lg border bg-white" />;
  }
}

function TextArea({ driveId, file }: { driveId: string; file: DriveFile }) {
  const [result, setResult] = useState<TextPreview | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    api.previewText(driveId, file.fid).then(
      (r) => !cancelled && setResult(r),
      (e: unknown) => !cancelled && setError(errorMessage(e)),
    );
    return () => {
      cancelled = true;
    };
  }, [driveId, file.fid]);

  if (error) return <Placeholder file={file} message={error} />;
  if (!result) {
    return (
      <div className="flex h-48 items-center justify-center rounded-lg border bg-muted/40">
        <Spinner />
      </div>
    );
  }
  return (
    <div className="space-y-2">
      <pre className="max-h-[60vh] overflow-auto rounded-lg border bg-muted/40 p-3 font-mono text-xs leading-relaxed break-all whitespace-pre-wrap">
        {result.text || "（空文件）"}
      </pre>
      {result.truncated && <p className="text-xs text-muted-foreground">文件较大，只显示了开头部分。</p>}
    </div>
  );
}

function Placeholder({ file, message }: { file: DriveFile; message: string }) {
  return (
    <div className="flex aspect-video flex-col items-center justify-center gap-3 rounded-lg border bg-muted/40 p-4 text-center">
      <FileIcon file={file} className="size-14" strokeWidth={1.25} />
      <p className="text-xs text-muted-foreground">{message}</p>
    </div>
  );
}

function Spinner() {
  return <Loader2 className="size-6 animate-spin text-muted-foreground" />;
}
