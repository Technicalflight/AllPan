import { useId, useMemo, useState, type FormEvent } from "react";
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
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { cn } from "@/lib/utils";
import { validateName } from "@/lib/validate";
import type { DriveFile } from "@/types/drive";

type Mode = "replace" | "affix" | "number";

export interface RenameItem {
  fid: string;
  name: string;
}

interface BatchRenameDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  files: DriveFile[];
  /** 当前目录的全部文件，用来检查重名 */
  siblings: DriveFile[];
  onSubmit: (items: RenameItem[]) => void;
}

export function BatchRenameDialog({ open, onOpenChange, ...formProps }: BatchRenameDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-xl">
        <BatchRenameForm
          key={formProps.files.map((f) => f.fid).join("\n")}
          onClose={() => onOpenChange(false)}
          {...formProps}
        />
      </DialogContent>
    </Dialog>
  );
}

/** 拆成主名和扩展名（含点）；文件夹和以点开头的名字没有扩展名 */
function splitName(file: DriveFile): [string, string] {
  const dot = file.isDir ? -1 : file.name.lastIndexOf(".");
  return dot > 0 ? [file.name.slice(0, dot), file.name.slice(dot)] : [file.name, ""];
}

function BatchRenameForm({
  files,
  siblings,
  onSubmit,
  onClose,
}: Omit<BatchRenameDialogProps, "open" | "onOpenChange"> & { onClose: () => void }) {
  const id = useId();
  const [mode, setMode] = useState<Mode>("replace");
  const [find, setFind] = useState("");
  const [replace, setReplace] = useState("");
  const [prefix, setPrefix] = useState("");
  const [suffix, setSuffix] = useState("");
  const [base, setBase] = useState("");
  const [start, setStart] = useState("1");
  const [digits, setDigits] = useState("2");

  const preview = useMemo(() => {
    const startNum = Math.max(0, Math.floor(Number(start) || 0));
    const width = Math.min(8, Math.max(1, Math.floor(Number(digits) || 1)));
    const next = files.map((file, i) => {
      const [stem, ext] = splitName(file);
      let name: string;
      if (mode === "replace") name = find ? file.name.split(find).join(replace) : file.name;
      else if (mode === "affix") name = `${prefix}${stem}${suffix}${ext}`;
      else name = `${base || stem}${String(startNum + i).padStart(width, "0")}${ext}`;
      return { file, name: name.trim() };
    });
    // 改名是逐个提交的，新名字不能和目录里其他现有名字撞上，也不能彼此重复
    const targets = new Set(files.map((f) => f.fid));
    const others = siblings.filter((f) => !targets.has(f.fid));
    const counts = new Map<string, number>();
    for (const { name } of next) counts.set(name, (counts.get(name) ?? 0) + 1);
    return next.map(({ file, name }) => {
      let error = name === file.name ? null : validateName(name, others);
      if (!error && (counts.get(name) ?? 0) > 1) error = "和本次其他文件重名";
      if (!error && name !== file.name && files.some((f) => f.fid !== file.fid && f.name === name)) {
        error = "和本次另一个文件的原名相同，请换个名字";
      }
      return { file, name, error, changed: name !== file.name };
    });
  }, [files, siblings, mode, find, replace, prefix, suffix, base, start, digits]);

  const changed = preview.filter((p) => p.changed);
  const hasError = preview.some((p) => p.error);

  function submit(e: FormEvent) {
    e.preventDefault();
    if (hasError || changed.length === 0) return;
    onSubmit(changed.map((p) => ({ fid: p.file.fid, name: p.name })));
    onClose();
  }

  const field = (key: string, label: string, value: string, set: (v: string) => void, extra?: object) => (
    <div className="grid gap-1.5">
      <Label htmlFor={`${id}-${key}`}>{label}</Label>
      <Input id={`${id}-${key}`} value={value} autoComplete="off" onChange={(e) => set(e.target.value)} {...extra} />
    </div>
  );

  return (
    <form onSubmit={submit} className="grid gap-4">
      <DialogHeader>
        <DialogTitle>批量重命名 {files.length} 项</DialogTitle>
        <DialogDescription>扩展名默认保留，下方可以预览改名结果</DialogDescription>
      </DialogHeader>
      <Tabs value={mode} onValueChange={(v) => setMode(v as Mode)}>
        <TabsList>
          <TabsTrigger value="replace">查找替换</TabsTrigger>
          <TabsTrigger value="affix">添加前后缀</TabsTrigger>
          <TabsTrigger value="number">按序号</TabsTrigger>
        </TabsList>
      </Tabs>
      {mode === "replace" && (
        <div className="grid grid-cols-2 gap-3">
          {field("find", "查找", find, setFind, { autoFocus: true })}
          {field("replace", "替换为", replace, setReplace)}
        </div>
      )}
      {mode === "affix" && (
        <div className="grid grid-cols-2 gap-3">
          {field("prefix", "前缀", prefix, setPrefix, { autoFocus: true })}
          {field("suffix", "后缀（加在扩展名前）", suffix, setSuffix)}
        </div>
      )}
      {mode === "number" && (
        <div className="grid grid-cols-[1fr_6rem_6rem] gap-3">
          {field("base", "名称（留空沿用原名）", base, setBase, { autoFocus: true })}
          {field("start", "起始序号", start, setStart, { inputMode: "numeric" })}
          {field("digits", "位数", digits, setDigits, { inputMode: "numeric" })}
        </div>
      )}
      <ScrollArea className="h-56 rounded-lg border">
        <ul className="divide-y text-sm">
          {preview.map(({ file, name, error, changed }) => (
            <li key={file.fid} className="grid grid-cols-2 gap-3 px-3 py-1.5">
              <span className="truncate text-muted-foreground" title={file.name}>
                {file.name}
              </span>
              <span className="min-w-0">
                <span
                  className={cn("block truncate", changed ? "font-medium" : "text-muted-foreground", error && "text-destructive")}
                  title={name}
                >
                  {name || "（空）"}
                </span>
                {error && <span className="block truncate text-xs text-destructive">{error}</span>}
              </span>
            </li>
          ))}
        </ul>
      </ScrollArea>
      <DialogFooter>
        <span className="mr-auto self-center text-xs text-muted-foreground">
          {hasError ? "有名称不可用，请调整" : `将修改 ${changed.length} 项`}
        </span>
        <DialogClose render={<Button type="button" variant="outline" />}>取消</DialogClose>
        <Button type="submit" disabled={hasError || changed.length === 0}>
          重命名
        </Button>
      </DialogFooter>
    </form>
  );
}
