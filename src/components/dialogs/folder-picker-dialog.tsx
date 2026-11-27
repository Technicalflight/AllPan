import { Fragment, useEffect, useMemo, useState } from "react";
import { ChevronRight, Folder, Loader2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { ScrollArea } from "@/components/ui/scroll-area";
import { errorMessage } from "@/lib/api";
import { useAppStore } from "@/store/app-store";
import type { DriveAccount, DriveFile } from "@/types/drive";

/** save 是把别人分享的文件保存到自己的网盘 */
export type PickMode = "move" | "copy" | "save";

export interface FolderTarget {
  fid: string;
  name: string;
}

const VERB: Record<PickMode, string> = { move: "移动", copy: "复制", save: "保存" };

interface FolderPickerDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  drive: DriveAccount;
  mode: PickMode;
  files: DriveFile[];
  /** 文件当前所在的目录，移动到这里没有意义 */
  sourceFid: string;
  /** 失败时抛出，错误显示在对话框里 */
  onConfirm: (target: FolderTarget) => Promise<void>;
}

/** 选择移动或复制的目标文件夹，目录内容和文件浏览共用缓存 */
export function FolderPickerDialog(props: FolderPickerDialogProps) {
  return (
    <Dialog open={props.open} onOpenChange={props.onOpenChange}>
      <DialogContent className="sm:max-w-lg">
        <Picker {...props} />
      </DialogContent>
    </Dialog>
  );
}

function Picker({ drive, mode, files, sourceFid, onConfirm, onOpenChange }: FolderPickerDialogProps) {
  const { listChildren, loadChildren } = useAppStore();
  const [path, setPath] = useState<FolderTarget[]>([{ fid: drive.rootFid, name: drive.name }]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const current = path[path.length - 1];
  const children = listChildren(drive.id, current.fid);
  const verb = VERB[mode];

  const folders = useMemo(
    () => (children ?? []).filter((f) => f.isDir).sort((a, b) => a.name.localeCompare(b.name, "zh-CN")),
    [children],
  );
  // 选中的文件夹不能作为目标，也就进不去它的子目录
  const selected = useMemo(() => new Set(files.filter((f) => f.isDir).map((f) => f.fid)), [files]);
  const alreadyHere = mode === "move" && current.fid === sourceFid;

  useEffect(() => {
    let cancelled = false;
    setLoadError(null);
    loadChildren(drive.id, current.fid).catch((e: unknown) => {
      if (!cancelled) setLoadError(errorMessage(e));
    });
    return () => {
      cancelled = true;
    };
  }, [drive.id, current.fid, loadChildren]);

  function enter(index: number) {
    setPath((p) => p.slice(0, index + 1));
    setSubmitError(null);
  }

  async function confirm() {
    if (submitting) return;
    setSubmitting(true);
    setSubmitError(null);
    try {
      await onConfirm(current);
      onOpenChange(false);
    } catch (e) {
      setSubmitError(errorMessage(e));
    } finally {
      setSubmitting(false);
    }
  }

  const title = files.length === 1 ? `${verb}「${files[0].name}」` : `${verb} ${files.length} 项`;

  let list;
  if (children === undefined) {
    list = loadError ? (
      <p className="p-6 text-center text-sm text-destructive">{loadError}</p>
    ) : (
      <div className="flex justify-center p-8">
        <Loader2 className="size-5 animate-spin text-muted-foreground" />
      </div>
    );
  } else if (folders.length === 0) {
    list = <p className="p-6 text-center text-sm text-muted-foreground">没有子文件夹</p>;
  } else {
    list = folders.map((folder) => {
      const blocked = selected.has(folder.fid);
      return (
        <button
          key={folder.fid}
          type="button"
          disabled={blocked || submitting}
          title={blocked ? `不能${verb}到所选文件夹里面` : undefined}
          onClick={() => {
            setPath((p) => [...p, { fid: folder.fid, name: folder.name }]);
            setSubmitError(null);
          }}
          className="flex w-full items-center gap-2 px-3 py-2 text-left text-sm hover:bg-muted disabled:cursor-not-allowed disabled:opacity-50 disabled:hover:bg-transparent"
        >
          <Folder className="size-4 shrink-0 text-amber-500" />
          <span className="min-w-0 flex-1 truncate">{folder.name}</span>
          {blocked ? (
            <span className="shrink-0 text-xs text-muted-foreground">已选中</span>
          ) : (
            <ChevronRight className="size-4 shrink-0 text-muted-foreground" />
          )}
        </button>
      );
    });
  }

  return (
    <div className="grid gap-4">
      <DialogHeader>
        <DialogTitle className="pr-6 break-all">{title}</DialogTitle>
        <DialogDescription>选择目标文件夹，进入后点「{verb}到此处」。</DialogDescription>
      </DialogHeader>

      <nav className="flex flex-wrap items-center gap-1 text-sm" aria-label="目标位置">
        {path.map((crumb, i) => (
          <Fragment key={crumb.fid}>
            {i > 0 && <ChevronRight className="size-3.5 text-muted-foreground" />}
            {i === path.length - 1 ? (
              <span className="max-w-48 truncate font-medium">{crumb.name}</span>
            ) : (
              <button
                type="button"
                disabled={submitting}
                className="max-w-48 truncate text-muted-foreground hover:text-foreground"
                onClick={() => enter(i)}
              >
                {crumb.name}
              </button>
            )}
          </Fragment>
        ))}
      </nav>

      <ScrollArea className="h-72 rounded-md border">{list}</ScrollArea>

      {submitError && (
        <p role="alert" className="rounded-md bg-destructive/10 px-3 py-2 text-sm text-destructive">
          {submitError}
        </p>
      )}

      <DialogFooter className="items-center">
        {alreadyHere && <span className="mr-auto text-xs text-muted-foreground">文件已经在这个文件夹里</span>}
        <DialogClose render={<Button type="button" variant="outline" />}>取消</DialogClose>
        <Button type="button" disabled={submitting || alreadyHere || children === undefined} onClick={confirm}>
          {submitting ? `正在${verb}…` : `${verb}到此处`}
        </Button>
      </DialogFooter>
    </div>
  );
}
