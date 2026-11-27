import React from "react";
import ReactDOM from "react-dom/client";
import { ThemeProvider } from "next-themes";
import App from "./App";
import { GlobalTooltip } from "@/components/common/global-tooltip";
import { Toaster } from "@/components/ui/sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { AppStoreProvider } from "@/store/app-store";
import "./index.css";

/** 输入框里保留系统的剪切/复制/粘贴菜单 */
function isEditable(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest("input, textarea, [contenteditable]:not([contenteditable='false'])") !== null;
}

// 屏蔽 WebView 自带的右键菜单（返回、刷新、检查…）；需要右键菜单的地方由组件自己画。
// 开发时按住 Shift 右键仍可调出原生菜单来检查元素
document.addEventListener("contextmenu", (e) => {
  if (import.meta.env.DEV && e.shiftKey) return;
  if (!isEditable(e.target)) e.preventDefault();
});

// 屏蔽会弹出浏览器界面的快捷键：查找栏（Ctrl+F / F3 / Ctrl+G）和打印对话框（Ctrl+P）。
// 只取消默认行为，不拦截事件，应用自己绑定的同名快捷键照常生效
document.addEventListener("keydown", (e) => {
  const key = e.key.toLowerCase();
  const ctrl = e.ctrlKey || e.metaKey;
  if (key === "f3" || (ctrl && (key === "f" || key === "g" || key === "p"))) e.preventDefault();
});

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <ThemeProvider attribute="class" defaultTheme="system" enableSystem disableTransitionOnChange storageKey="allpan.theme">
      <AppStoreProvider>
        <TooltipProvider>
          <App />
        </TooltipProvider>
        <GlobalTooltip />
        <Toaster position="bottom-right" />
      </AppStoreProvider>
    </ThemeProvider>
  </React.StrictMode>,
);
