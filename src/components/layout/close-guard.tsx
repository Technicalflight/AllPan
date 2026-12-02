import { useEffect, useRef, useState } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Checkbox } from "@/components/ui/checkbox";
import { useAppState, useAppActions } from "@/store/app-store";
import type { CloseAction } from "@/types/drive";

/**
 * 拦截窗口关闭（标题栏关闭按钮、Alt+F4、任务栏右键关闭都会走到这里），按设置隐藏到托盘、直接退出或弹窗询问。
 * 托盘菜单的「退出」由 Rust 端直接退出程序，不经过这里。
 */
export function CloseGuard() {
  const state = useAppState();
  const { updateSettings } = useAppActions();
  const [open, setOpen] = useState(false);
  const [remember, setRemember] = useState(false);
  // 监听只注册一次，用 ref 读最新设置
  const actionRef = useRef(state.settings.closeAction);
  actionRef.current = state.settings.closeAction;

  useEffect(() => {
    if (!isTauri()) return;
    const pending = getCurrentWindow().onCloseRequested((event) => {
      const action = actionRef.current;
      // 不阻止时 Tauri 会销毁窗口，最后一个窗口关掉后程序退出
      if (action === "exit") return;
      event.preventDefault();
      if (action === "tray") void getCurrentWindow().hide();
      else {
        setRemember(false);
        setOpen(true);
      }
    });
    return () => void pending.then((unlisten) => unlisten());
  }, []);

  const choose = (action: Exclude<CloseAction, "ask">) => {
    setOpen(false);
    if (remember) updateSettings({ closeAction: action });
    const win = getCurrentWindow();
    // destroy 不会再触发关闭事件
    void (action === "tray" ? win.hide() : win.destroy());
  };

  return (
    <AlertDialog open={open} onOpenChange={setOpen}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>关闭 AllPan？</AlertDialogTitle>
          <AlertDialogDescription>
            隐藏到托盘后，传输任务和集中盘会在后台继续运行，单击托盘图标可以重新打开窗口。退出程序会中断正在进行的传输。
          </AlertDialogDescription>
        </AlertDialogHeader>
        <label className="flex items-center gap-2 text-sm text-muted-foreground">
          <Checkbox checked={remember} onCheckedChange={(checked) => setRemember(checked === true)} />
          记住我的选择，不再询问（可在设置里修改）
        </label>
        <AlertDialogFooter>
          <AlertDialogCancel>取消</AlertDialogCancel>
          <AlertDialogAction variant="outline" onClick={() => choose("exit")}>
            退出程序
          </AlertDialogAction>
          <AlertDialogAction onClick={() => choose("tray")}>隐藏到托盘</AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
