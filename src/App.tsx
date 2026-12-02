import { useEffect, useState } from "react";
import { useTheme } from "next-themes";
import { AddDriveDialog } from "@/components/dialogs/add-drive-dialog";
import { FileBrowser } from "@/components/files/file-browser";
import { AggregateSearchPage } from "@/components/aggregate/aggregate-search-page";
import { AggregateTrashPage } from "@/components/aggregate/aggregate-trash-page";
import { DuplicatesPage } from "@/components/aggregate/duplicates-page";
import { SpacePage } from "@/components/aggregate/space-page";
import { HubPage } from "@/components/hub/hub-page";
import { McpPage } from "@/components/hub/mcp-page";
import { AppSidebar } from "@/components/layout/app-sidebar";
import { CloseGuard } from "@/components/layout/close-guard";
import { CommandPalette } from "@/components/layout/command-palette";
import { TitleBar } from "@/components/layout/title-bar";
import { TitleBarSlotProvider } from "@/components/layout/title-bar-slot";
import { Welcome } from "@/components/layout/welcome";
import { SettingsPage } from "@/components/settings/settings-page";
import { ShareCenterPage } from "@/components/share/share-center-page";
import { ShareLinkPage } from "@/components/share/share-link-page";
import { SyncPage } from "@/components/sync/sync-page";
import { TransferList } from "@/components/transfers/transfer-list";
import { TrashPage } from "@/components/trash/trash-page";
import { SidebarInset, SidebarProvider } from "@/components/ui/sidebar";
import { toast } from "sonner";
import { onClipboardShare } from "@/lib/api";
import { accentColor } from "@/lib/theme";
import { useAppState } from "@/store/app-store";
import type { AppView } from "@/types/drive";

function App() {
  const state = useAppState();
  const [view, setView] = useState<AppView>({ type: "drive", driveId: "" });
  const [addOpen, setAddOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const { resolvedTheme } = useTheme();

  // 主题色与密度：内联变量覆盖 index.css 的默认值；深浅色切换时重算
  useEffect(() => {
    const root = document.documentElement;
    const primary = accentColor(state.settings.accent, resolvedTheme);
    if (primary) root.style.setProperty("--primary", primary);
    else root.style.removeProperty("--primary");
    root.dataset.density = state.settings.density;
  }, [state.settings.accent, state.settings.density, resolvedTheme]);

  // Ctrl+K 全局唤起命令面板
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPaletteOpen((prev) => !prev);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // 剪贴板里识别到网盘链接/口令：弹「去转存」引导，点按钮带着原文跳转解析页
  useEffect(() => {
    const unlisten = onClipboardShare(({ label, text }) => {
      toast(`检测到${label}分享`, {
        description: text.length > 100 ? `${text.slice(0, 100)}…` : text,
        action: { label: "去转存", onClick: () => setView({ type: "shareLink", text }) },
        duration: 8000,
      });
    });
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, []);

  // 选中的网盘不存在（列表刚加载完、或已被移除）时回退到第一个网盘
  let shown: AppView = view;
  if ((view.type === "drive" || view.type === "trash") && !state.drives.some((d) => d.id === view.driveId)) {
    shown = { type: "drive", driveId: state.drives[0]?.id ?? "" };
  }
  const shownDrive =
    shown.type === "drive" || shown.type === "trash" ? state.drives.find((d) => d.id === shown.driveId) : undefined;

  let content;
  if (shown.type === "transfers") content = <TransferList />;
  else if (shown.type === "settings") content = <SettingsPage />;
  else if (shown.type === "shareLink") content = <ShareLinkPage initialText={shown.text} />;
  else if (shown.type === "shareCenter") content = <ShareCenterPage />;
  else if (shown.type === "sync") content = <SyncPage />;
  else if (shown.type === "hub") content = <HubPage />;
  else if (shown.type === "mcp") content = <McpPage onOpenHub={() => setView({ type: "hub" })} />;
  else if (shown.type === "aggregateSearch")
    content = <AggregateSearchPage keyword={shown.keyword} onOpenDrive={(driveId) => setView({ type: "drive", driveId })} />;
  else if (shown.type === "aggregateTrash") content = <AggregateTrashPage />;
  else if (shown.type === "duplicates") content = <DuplicatesPage />;
  else if (shown.type === "space") content = <SpacePage />;
  else if (shownDrive && shown.type === "trash") {
    content = (
      <TrashPage
        key={shownDrive.id}
        drive={shownDrive}
        onBack={() => setView({ type: "drive", driveId: shownDrive.id })}
      />
    );
  } else if (shownDrive) content = <FileBrowser key={shownDrive.id} drive={shownDrive} />;
  else if (state.drivesLoaded) content = <Welcome onAddDrive={() => setAddOpen(true)} />;
  else content = null;

  return (
    <TitleBarSlotProvider>
      {/* 标题栏放在 SidebarProvider 内，才能使用侧边栏折叠按钮 */}
      <SidebarProvider className="h-svh flex-col overflow-hidden">
        <TitleBar />
        <div className="flex min-h-0 flex-1 overflow-hidden">
          <AppSidebar view={shown} onViewChange={setView} onAddDrive={() => setAddOpen(true)} />
          <SidebarInset className="min-w-0 overflow-hidden">
            {/* 换页面时整页淡入；同一页面内的刷新不重新播放 */}
            <div
              key={`${shown.type}:${"driveId" in shown ? shown.driveId : ""}`}
              className="flex min-h-0 flex-1 flex-col overflow-hidden animate-in fade-in-0 duration-200"
            >
              {content}
            </div>
          </SidebarInset>
        </div>
        <AddDriveDialog
          open={addOpen}
          onOpenChange={setAddOpen}
          onAdded={(drive) => setView({ type: "drive", driveId: drive.id })}
        />
        <CommandPalette
          open={paletteOpen}
          onOpenChange={setPaletteOpen}
          onNavigate={(view) => {
            setView(view);
            setPaletteOpen(false);
          }}
        />
        <CloseGuard />
      </SidebarProvider>
    </TitleBarSlotProvider>
  );
}

export default App;
