import { memo, type MouseEvent, type ReactNode } from "react";
import { ArrowDown, ArrowUp, ArrowUpDown } from "lucide-react";
import { FileTile, fileTypeLabel } from "@/components/common/file-icon";
import { Checkbox } from "@/components/ui/checkbox";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { formatSize } from "@/lib/format";
import type { SortKey, SortState } from "@/lib/sort-files";
import { cn } from "@/lib/utils";
import type { DriveFile } from "@/types/drive";

export interface FileViewProps {
  files: DriveFile[];
  selected: Set<string>;
  cursor: string | null;
  onItemClick: (file: DriveFile, e: MouseEvent) => void;
  onToggle: (fid: string, checked: boolean) => void;
  onActivate: (file: DriveFile) => void;
  renderActions: (file: DriveFile) => ReactNode;
}

/** 行级回调包：行组件 memo 的前提是这些引用稳定（file-browser 用 latest-ref 壳保证） */
interface RowCallbacks {
  onItemClick: (file: DriveFile, e: MouseEvent) => void;
  onToggle: (fid: string, checked: boolean) => void;
  onActivate: (file: DriveFile) => void;
  renderActions: (file: DriveFile) => ReactNode;
}

// 复选框、操作菜单等控件不应触发行内选中/打开
const stopPropagation = {
  onClick: (e: MouseEvent) => e.stopPropagation(),
  onDoubleClick: (e: MouseEvent) => e.stopPropagation(),
};

function NameButton({ file, onActivate, className }: { file: DriveFile; onActivate: () => void; className?: string }) {
  return (
    <button
      type="button"
      title={file.name}
      className={cn(
        "truncate rounded-sm underline-offset-2 outline-none hover:text-primary hover:underline focus-visible:ring-2 focus-visible:ring-ring/50",
        className,
      )}
      onClick={(e) => {
        e.stopPropagation();
        onActivate();
      }}
      onDoubleClick={(e) => e.stopPropagation()}
    >
      {file.name}
    </button>
  );
}

// 行组件 memo 化：勾选/选中态只影响变化的两行，其余行不再整列表重渲染
const ListRow = memo(function ListRow({
  file,
  index,
  isSelected,
  isCursor,
  onItemClick,
  onToggle,
  onActivate,
  renderActions,
}: {
  file: DriveFile;
  index: number;
  isSelected: boolean;
  isCursor: boolean;
} & RowCallbacks) {
  return (
    <TableRow
      data-fid={file.fid}
      data-state={isSelected ? "selected" : undefined}
      data-cursor={isCursor || undefined}
      style={{ "--i": index } as React.CSSProperties}
      className={cn(
        "group/row motion-enter cursor-default border-0 transition-[background-color,box-shadow] duration-150 hover:bg-muted/60 data-[state=selected]:bg-primary/8 data-[state=selected]:hover:bg-primary/12",
        // 键盘光标：左侧主色竖条
        "data-[cursor=true]:shadow-[inset_3px_0_0_var(--primary)]",
      )}
      onClick={(e) => onItemClick(file, e)}
      onDoubleClick={() => onActivate(file)}
    >
      <TableCell className="border-b border-border/60 pl-4" {...stopPropagation}>
        <Checkbox
          checked={isSelected}
          onCheckedChange={(checked) => onToggle(file.fid, checked)}
          aria-label={`选择 ${file.name}`}
        />
      </TableCell>
      <TableCell className="max-w-0 border-b border-border/60 py-1.5">
        <div className="flex items-center gap-3">
          <FileTile file={file} />
          <NameButton file={file} onActivate={() => onActivate(file)} className="text-left" />
        </div>
      </TableCell>
      <TableCell className="border-b border-border/60 text-right text-xs text-muted-foreground tabular-nums">
        {file.isDir ? "—" : formatSize(file.size)}
      </TableCell>
      <TableCell className="border-b border-border/60 text-xs text-muted-foreground tabular-nums">
        {file.time ?? "—"}
      </TableCell>
      <TableCell
        className="border-b border-border/60 pr-3 opacity-0 transition-opacity group-hover/row:opacity-100 group-data-[state=selected]/row:opacity-100 has-[[data-popup-open]]:opacity-100 focus-within:opacity-100"
        {...stopPropagation}
      >
        {renderActions(file)}
      </TableCell>
    </TableRow>
  );
});

interface FileListViewProps extends FileViewProps {
  sort: SortState;
  onSort: (key: SortKey) => void;
  onToggleAll: (checked: boolean) => void;
}

export function FileListView({
  files,
  selected,
  cursor,
  onItemClick,
  onToggle,
  onActivate,
  renderActions,
  sort,
  onSort,
  onToggleAll,
}: FileListViewProps) {
  const selectedCount = files.filter((f) => selected.has(f.fid)).length;
  const allChecked = files.length > 0 && selectedCount === files.length;

  return (
    <Table className="border-separate border-spacing-0">
      <TableHeader className="sticky top-0 z-10 bg-background/90 backdrop-blur-sm [&_tr]:border-0">
        <TableRow className="hover:bg-transparent">
          <TableHead className="h-9 w-10 border-b pl-4">
            <Checkbox
              checked={allChecked}
              indeterminate={selectedCount > 0 && !allChecked}
              onCheckedChange={(checked) => onToggleAll(checked)}
              aria-label="全选"
            />
          </TableHead>
          <SortHead label="名称" sortKey="name" sort={sort} onSort={onSort} />
          <SortHead label="大小" sortKey="size" sort={sort} onSort={onSort} className="w-28" alignRight />
          <SortHead label="修改时间" sortKey="time" sort={sort} onSort={onSort} className="w-44" />
          <TableHead className="h-9 w-12 border-b" />
        </TableRow>
      </TableHeader>
      <TableBody>
        {files.map((file, i) => (
          <ListRow
            key={file.fid}
            file={file}
            index={i}
            isSelected={selected.has(file.fid)}
            isCursor={cursor === file.fid}
            onItemClick={onItemClick}
            onToggle={onToggle}
            onActivate={onActivate}
            renderActions={renderActions}
          />
        ))}
      </TableBody>
    </Table>
  );
}

function SortHead({
  label,
  sortKey,
  sort,
  onSort,
  className,
  alignRight,
}: {
  label: string;
  sortKey: SortKey;
  sort: SortState;
  onSort: (key: SortKey) => void;
  className?: string;
  alignRight?: boolean;
}) {
  const active = sort.key === sortKey;
  const Icon = !active ? ArrowUpDown : sort.desc ? ArrowDown : ArrowUp;
  return (
    <TableHead className={cn("h-9 border-b", alignRight && "text-right", className)}>
      <button
        type="button"
        className={cn(
          "group/sort inline-flex items-center gap-1 rounded-sm text-xs font-medium text-muted-foreground transition-colors hover:text-foreground",
          alignRight && "flex-row-reverse",
          active && "text-foreground",
        )}
        onClick={() => onSort(sortKey)}
      >
        {label}
        <Icon
          className={cn("size-3.5 transition-opacity", !active && "opacity-0 group-hover/sort:opacity-50", active && "text-primary")}
        />
      </button>
    </TableHead>
  );
}

const GRID_CLASS = "grid grid-cols-[repeat(auto-fill,minmax(8.5rem,1fr))] gap-3 p-4";

const GridTile = memo(function GridTile({
  file,
  index,
  isSelected,
  isCursor,
  anySelected,
  onItemClick,
  onToggle,
  onActivate,
  renderActions,
}: {
  file: DriveFile;
  index: number;
  isSelected: boolean;
  isCursor: boolean;
  anySelected: boolean;
} & RowCallbacks) {
  return (
    <div
      data-fid={file.fid}
      data-selected={isSelected || undefined}
      data-cursor={isCursor || undefined}
      title={`${file.name}\n${fileTypeLabel(file)}`}
      style={{ "--i": index } as React.CSSProperties}
      className={cn(
        "group/card motion-enter relative flex cursor-default flex-col items-center gap-2.5 rounded-xl border bg-card px-3 pt-6 pb-3 text-center shadow-(--shadow-soft) transition-[box-shadow,border-color,background-color,translate,scale] duration-150",
        "hover:-translate-y-0.5 hover:border-foreground/15 hover:shadow-(--shadow-lift) active:scale-[0.98]",
        "data-[cursor=true]:ring-2 data-[cursor=true]:ring-ring/40",
        "data-[selected=true]:border-primary/50 data-[selected=true]:bg-primary/6 data-[selected=true]:ring-1 data-[selected=true]:ring-primary/30",
      )}
      onClick={(e) => onItemClick(file, e)}
      onDoubleClick={() => onActivate(file)}
    >
      <div
        className={cn(
          "absolute top-2 left-2 opacity-0 transition-opacity group-hover/card:opacity-100",
          anySelected && "opacity-100",
        )}
        {...stopPropagation}
      >
        <Checkbox
          checked={isSelected}
          onCheckedChange={(checked) => onToggle(file.fid, checked)}
          aria-label={`选择 ${file.name}`}
          className="bg-background"
        />
      </div>
      <div
        className="absolute top-1 right-1 opacity-0 transition-opacity group-hover/card:opacity-100 has-[[data-popup-open]]:opacity-100 focus-within:opacity-100"
        {...stopPropagation}
      >
        {renderActions(file)}
      </div>
      <FileTile file={file} size="lg" className="transition-transform duration-200 group-hover/card:scale-105" />
      <div className="flex w-full min-w-0 flex-col gap-0.5">
        <NameButton file={file} onActivate={() => onActivate(file)} className="w-full text-[13px] font-medium" />
        <span className="text-[11px] text-muted-foreground tabular-nums">
          {file.isDir ? (file.time?.slice(0, 10) ?? "文件夹") : formatSize(file.size)}
        </span>
      </div>
    </div>
  );
});

export function FileGridView({ files, selected, cursor, onItemClick, onToggle, onActivate, renderActions }: FileViewProps) {
  const anySelected = files.some((f) => selected.has(f.fid));

  return (
    <div data-slot="file-grid" className={GRID_CLASS}>
      {files.map((file, i) => (
        <GridTile
          key={file.fid}
          file={file}
          index={i}
          isSelected={selected.has(file.fid)}
          isCursor={cursor === file.fid}
          anySelected={anySelected}
          onItemClick={onItemClick}
          onToggle={onToggle}
          onActivate={onActivate}
          renderActions={renderActions}
        />
      ))}
    </div>
  );
}

export function FileListSkeleton() {
  return (
    <div className="space-y-0.5 p-3">
      {Array.from({ length: 9 }, (_, i) => (
        <div key={i} className="flex items-center gap-3 px-1 py-2" style={{ opacity: 1 - i * 0.08 }}>
          <Skeleton className="size-4 rounded-[4px]" />
          <Skeleton className="size-7 rounded-md" />
          <Skeleton className="h-3.5 max-w-64 flex-1" />
          <Skeleton className="ml-auto h-3 w-14" />
          <Skeleton className="h-3 w-28" />
        </div>
      ))}
    </div>
  );
}

export function FileGridSkeleton() {
  return (
    <div className={GRID_CLASS}>
      {Array.from({ length: 12 }, (_, i) => (
        <div key={i} className="flex flex-col items-center gap-2.5 rounded-xl border px-3 pt-6 pb-3">
          <Skeleton className="size-16 rounded-2xl" />
          <Skeleton className="h-3.5 w-20" />
          <Skeleton className="h-3 w-12" />
        </div>
      ))}
    </div>
  );
}
