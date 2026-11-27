import type { DriveFile } from "@/types/drive";

// Windows 与主流网盘都不接受的字符
const INVALID_CHARS = /[\\/:*?"<>|]/;

export function validateName(name: string, siblings: DriveFile[], selfFid?: string): string | null {
  const value = name.trim();
  if (!value) return "名称不能为空";
  if (value === "." || value === "..") return "名称不能是 . 或 ..";
  if (INVALID_CHARS.test(value)) return '名称不能包含 \\ / : * ? " < > |';
  if (value.length > 255) return "名称不能超过 255 个字符";
  if (siblings.some((f) => f.fid !== selfFid && f.name === value)) {
    return "当前目录已存在同名文件或文件夹";
  }
  return null;
}

/** 同名时追加 " (1)"、" (2)"……，保留扩展名 */
export function uniqueName(siblings: DriveFile[], name: string): string {
  const names = new Set(siblings.map((f) => f.name));
  if (!names.has(name)) return name;
  const dot = name.lastIndexOf(".");
  const base = dot > 0 ? name.slice(0, dot) : name;
  const ext = dot > 0 ? name.slice(dot) : "";
  for (let i = 1; ; i++) {
    const candidate = `${base} (${i})${ext}`;
    if (!names.has(candidate)) return candidate;
  }
}
