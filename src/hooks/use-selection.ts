import { useMemo, useState } from "react";

/**
 * 文件管理器式的多选：单击单选、Ctrl 切换、Shift 连选，
 * 键盘方向键移动光标（cursor），Shift+方向键从锚点（anchor）扩展。
 */
export function useSelection(ids: string[]) {
  const [raw, setRaw] = useState<Set<string>>(() => new Set());
  const [anchor, setAnchor] = useState<string | null>(null);
  const [cursor, setCursor] = useState<string | null>(null);

  // 被搜索过滤掉或已删除的条目不算已选
  const selected = useMemo(() => {
    const visible = new Set(ids);
    return new Set([...raw].filter((id) => visible.has(id)));
  }, [ids, raw]);

  function range(from: string, to: string): string[] {
    const a = ids.indexOf(from);
    const b = ids.indexOf(to);
    if (a === -1 || b === -1) return [to];
    return ids.slice(Math.min(a, b), Math.max(a, b) + 1);
  }

  function select(id: string) {
    setRaw(new Set([id]));
    setAnchor(id);
    setCursor(id);
  }

  function toggle(id: string, checked: boolean) {
    const next = new Set(selected);
    if (checked) next.add(id);
    else next.delete(id);
    setRaw(next);
    setAnchor(id);
    setCursor(id);
  }

  function click(id: string, { ctrl, shift }: { ctrl: boolean; shift: boolean }) {
    if (shift && anchor) {
      const ids = range(anchor, id);
      setRaw(ctrl ? new Set([...selected, ...ids]) : new Set(ids));
      setCursor(id);
    } else if (ctrl) {
      toggle(id, !selected.has(id));
    } else {
      select(id);
    }
  }

  function moveTo(index: number, extend: boolean) {
    if (ids.length === 0) return;
    const id = ids[Math.max(0, Math.min(ids.length - 1, index))];
    if (extend && anchor) {
      setRaw(new Set(range(anchor, id)));
      setCursor(id);
    } else {
      select(id);
    }
  }

  function move(delta: number, extend: boolean) {
    const from = cursor ? ids.indexOf(cursor) : -1;
    moveTo(from === -1 ? (delta > 0 ? 0 : ids.length - 1) : from + delta, extend);
  }

  return {
    selected,
    cursor,
    select,
    toggle,
    click,
    move,
    moveTo,
    selectAll: () => setRaw(new Set(ids)),
    clear: () => {
      setRaw(new Set());
      setAnchor(null);
      setCursor(null);
    },
  };
}
