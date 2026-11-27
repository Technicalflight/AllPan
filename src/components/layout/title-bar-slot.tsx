import { createContext, useContext, useState, type ReactNode } from "react";

// 标题栏中间的插槽：各页面通过 PageHeader 把面包屑、搜索等内容 portal 进来。
const SlotContext = createContext<HTMLElement | null>(null);
const SetSlotContext = createContext<(el: HTMLElement | null) => void>(() => {});

export function TitleBarSlotProvider({ children }: { children: ReactNode }) {
  const [slot, setSlot] = useState<HTMLElement | null>(null);
  return (
    <SetSlotContext.Provider value={setSlot}>
      <SlotContext.Provider value={slot}>{children}</SlotContext.Provider>
    </SetSlotContext.Provider>
  );
}

export function useTitleBarSlot(): HTMLElement | null {
  return useContext(SlotContext);
}

export function useSetTitleBarSlot(): (el: HTMLElement | null) => void {
  return useContext(SetSlotContext);
}
