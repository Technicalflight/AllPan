// 文件操作菜单项的统一定义，同时供行内下拉菜单和右键菜单渲染。
import type { LucideIcon } from "lucide-react";
import { ContextMenuItem, ContextMenuSeparator, ContextMenuShortcut } from "@/components/ui/context-menu";
import { DropdownMenuItem, DropdownMenuSeparator, DropdownMenuShortcut } from "@/components/ui/dropdown-menu";
import { formatShortcut } from "@/lib/shortcuts";

export interface MenuAction {
  key: string;
  label: string;
  icon: LucideIcon;
  shortcut?: readonly string[];
  destructive?: boolean;
  disabled?: boolean;
  onSelect: () => void;
}

export type MenuEntry = MenuAction | "separator";

export function DropdownMenuEntries({ entries }: { entries: MenuEntry[] }) {
  return (
    <>
      {entries.map((entry, i) =>
        entry === "separator" ? (
          <DropdownMenuSeparator key={`sep-${i}`} />
        ) : (
          <DropdownMenuItem
            key={entry.key}
            variant={entry.destructive ? "destructive" : "default"}
            disabled={entry.disabled}
            onClick={entry.onSelect}
          >
            <entry.icon />
            {entry.label}
            {entry.shortcut && <DropdownMenuShortcut>{formatShortcut(entry.shortcut)}</DropdownMenuShortcut>}
          </DropdownMenuItem>
        ),
      )}
    </>
  );
}

export function ContextMenuEntries({ entries }: { entries: MenuEntry[] }) {
  return (
    <>
      {entries.map((entry, i) =>
        entry === "separator" ? (
          <ContextMenuSeparator key={`sep-${i}`} />
        ) : (
          <ContextMenuItem
            key={entry.key}
            variant={entry.destructive ? "destructive" : "default"}
            disabled={entry.disabled}
            onClick={entry.onSelect}
          >
            <entry.icon />
            {entry.label}
            {entry.shortcut && <ContextMenuShortcut>{formatShortcut(entry.shortcut)}</ContextMenuShortcut>}
          </ContextMenuItem>
        ),
      )}
    </>
  );
}
