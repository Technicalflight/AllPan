import { ArrowDownUp, Link2, Plus, ShieldCheck } from "lucide-react";
import { DriveIcon } from "@/components/common/file-icon";
import { WelcomeArt } from "@/components/common/illustrations";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { DRIVE_KIND_LIST } from "@/lib/drive-kinds";

/** 和添加网盘弹窗里的列表一致：本地磁盘不能添加，不展示 */
const SHOWCASE = DRIVE_KIND_LIST.filter((m) => m.kind !== "local");

const FEATURES = [
  { icon: ArrowDownUp, title: "多线程传输", text: "分段并发下载，断点续传" },
  { icon: Link2, title: "分享解析", text: "粘贴分享文案，直接浏览和下载" },
  { icon: ShieldCheck, title: "凭据安全", text: "登录信息只存在系统凭据管理器" },
];

export function Welcome({ onAddDrive }: { onAddDrive: () => void }) {
  return (
    <>
      <PageHeader>
        <h1 className="pointer-events-none text-sm font-medium">欢迎</h1>
      </PageHeader>
      <div className="relative flex flex-1 flex-col items-center justify-center overflow-y-auto p-8 text-center">
        {/* 背景光晕 */}
        <div className="pointer-events-none absolute top-1/2 left-1/2 size-[36rem] -translate-x-1/2 -translate-y-[60%] rounded-full bg-primary/8 blur-3xl" />
        <div className="relative flex flex-col items-center gap-6 animate-in fade-in-0 slide-in-from-bottom-2 duration-500">
          <WelcomeArt className="w-64" />
          <div className="space-y-2">
            <h2 className="text-2xl font-semibold tracking-tight">把所有网盘放进一个窗口</h2>
            <p className="text-sm text-muted-foreground">添加你的第一个网盘，统一浏览、传输和分享文件。</p>
          </div>
          <div className="flex max-w-xl flex-wrap justify-center gap-2">
            {SHOWCASE.map((d) => (
              <span
                key={d.kind}
                className="inline-flex items-center gap-1.5 rounded-full border bg-card px-2.5 py-1 text-xs text-muted-foreground shadow-(--shadow-soft)"
              >
                <DriveIcon kind={d.kind} className="size-3.5" />
                {d.label}
              </span>
            ))}
          </div>
          <Button size="lg" className="px-5 shadow-md shadow-primary/20" onClick={onAddDrive}>
            <Plus />
            添加网盘
          </Button>
        </div>
        <div className="relative mt-12 grid w-full max-w-2xl grid-cols-1 gap-3 animate-in fade-in-0 duration-700 sm:grid-cols-3">
          {FEATURES.map(({ icon: Icon, title, text }) => (
            <div key={title} className="rounded-xl border bg-card/70 p-4 text-left shadow-(--shadow-soft)">
              <Icon className="mb-2 size-4 text-primary" />
              <p className="text-sm font-medium">{title}</p>
              <p className="mt-0.5 text-xs text-muted-foreground">{text}</p>
            </div>
          ))}
        </div>
      </div>
    </>
  );
}
