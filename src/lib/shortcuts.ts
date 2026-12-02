export const SHORTCUTS = {
  open: ["Enter"],
  preview: ["Space"],
  rename: ["F2"],
  delete: ["Del"],
  selectAll: ["Ctrl", "A"],
  clearSelection: ["Esc"],
  goUp: ["Backspace"],
  newFolder: ["Ctrl", "Shift", "N"],
  upload: ["Ctrl", "U"],
  refresh: ["F5"],
  search: ["Ctrl", "F"],
  palette: ["Ctrl", "K"],
  help: ["?"],
} as const satisfies Record<string, readonly string[]>;

export function formatShortcut(keys: readonly string[]): string {
  return keys.join("+");
}

export interface ShortcutItem {
  label: string;
  keys: readonly string[];
}

export const SHORTCUT_GROUPS: { title: string; items: ShortcutItem[] }[] = [
  {
    title: "导航",
    items: [
      { label: "打开文件夹 / 预览文件", keys: SHORTCUTS.open },
      { label: "返回上一级", keys: SHORTCUTS.goUp },
      { label: "移动焦点", keys: ["↑", "↓", "←", "→"] },
      { label: "第一项 / 最后一项", keys: ["Home", "End"] },
      { label: "搜索当前目录", keys: SHORTCUTS.search },
      { label: "刷新", keys: SHORTCUTS.refresh },
    ],
  },
  {
    title: "选择",
    items: [
      { label: "全选", keys: SHORTCUTS.selectAll },
      { label: "取消选择", keys: SHORTCUTS.clearSelection },
      { label: "多选", keys: ["Ctrl", "点击"] },
      { label: "连续选择", keys: ["Shift", "点击"] },
      { label: "扩展选择", keys: ["Shift", "方向键"] },
    ],
  },
  {
    title: "文件操作",
    items: [
      { label: "预览文件", keys: SHORTCUTS.preview },
      { label: "重命名", keys: SHORTCUTS.rename },
      { label: "删除", keys: SHORTCUTS.delete },
      { label: "新建文件夹", keys: SHORTCUTS.newFolder },
      { label: "上传文件", keys: SHORTCUTS.upload },
    ],
  },
  {
    title: "其他",
    items: [
      { label: "命令面板（搜页面/网盘/文件）", keys: SHORTCUTS.palette },
      { label: "显示快捷键", keys: SHORTCUTS.help },
    ],
  },
];
