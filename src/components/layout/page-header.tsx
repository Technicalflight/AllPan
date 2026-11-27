import type { ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTitleBarSlot } from "@/components/layout/title-bar-slot";

/** 页面标题区：渲染到自绘标题栏中间的插槽里，页面内不再单独占一行。 */
export function PageHeader({ children, actions }: { children: ReactNode; actions?: ReactNode }) {
  const slot = useTitleBarSlot();
  if (!slot) return null;
  return createPortal(
    <>
      <div data-tauri-drag-region className="flex h-full min-w-0 flex-1 items-center">
        {children}
      </div>
      {actions && <div className="flex items-center gap-2">{actions}</div>}
    </>,
    slot,
  );
}
