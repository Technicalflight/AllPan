import type { DriveFile } from "@/types/drive";

export type SortKey = "name" | "size" | "time";

export interface SortState {
  key: SortKey;
  desc: boolean;
}

export const SORT_LABELS: Record<SortKey, string> = {
  name: "名称",
  size: "大小",
  time: "修改时间",
};

const collator = new Intl.Collator("zh-CN", { numeric: true });

export function compareFiles(a: DriveFile, b: DriveFile, sort: SortState): number {
  // 文件夹始终排在前面，不随升降序翻转
  if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
  let r = 0;
  if (sort.key === "size") r = (a.size ?? 0) - (b.size ?? 0);
  else if (sort.key === "time") r = (a.time ?? "").localeCompare(b.time ?? "");
  if (r === 0) r = collator.compare(a.name, b.name);
  return sort.desc ? -r : r;
}
