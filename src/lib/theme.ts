/** 主题色预设：浅色/深色各一组 --primary 值（oklch，与 index.css 同风格）。
 *  应用方式是往 <html> 上写内联变量，跟随深浅色切换时重写 */
export interface AccentPreset {
  id: string;
  label: string;
  light: string;
  dark: string;
}

export const ACCENTS: AccentPreset[] = [
  { id: "blue", label: "云端蓝", light: "oklch(0.56 0.2 260)", dark: "oklch(0.64 0.18 260)" },
  { id: "cyan", label: "晴空青", light: "oklch(0.55 0.14 210)", dark: "oklch(0.65 0.13 210)" },
  { id: "green", label: "森林绿", light: "oklch(0.55 0.16 150)", dark: "oklch(0.66 0.15 150)" },
  { id: "orange", label: "落日橙", light: "oklch(0.6 0.17 55)", dark: "oklch(0.68 0.16 55)" },
  { id: "violet", label: "鸢尾紫", light: "oklch(0.55 0.21 300)", dark: "oklch(0.65 0.19 300)" },
  { id: "rose", label: "绯红", light: "oklch(0.55 0.2 350)", dark: "oklch(0.65 0.18 350)" },
];

/** index.css 里定义的默认主题蓝（id=blue 与之相同，未命中预设时清除内联覆盖即可回落） */
export const DEFAULT_ACCENT = "blue";

export function accentColor(id: string, resolvedTheme: string | undefined): string | undefined {
  return ACCENTS.find((a) => a.id === id)?.[resolvedTheme === "dark" ? "dark" : "light"];
}
