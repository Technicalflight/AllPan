import type { ReactNode } from "react";
import { CircleAlert, Loader2, RefreshCw, type LucideIcon } from "lucide-react";
import { ErrorArt } from "@/components/common/illustrations";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";

/** 列表为空、出错等占位状态：插画（或图标底块）+ 标题 + 说明 + 可选操作 */
export function StateView({
  icon: Icon,
  art,
  title,
  description,
  tone = "muted",
  action,
  className,
}: {
  icon?: LucideIcon;
  /** 插画，见 illustrations.tsx；给了就不显示 icon */
  art?: ReactNode;
  title: ReactNode;
  description?: ReactNode;
  tone?: "muted" | "danger" | "primary";
  action?: ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cn(
        "flex flex-col items-center justify-center gap-4 px-6 py-16 text-center animate-in fade-in-0 duration-300",
        className,
      )}
    >
      {art ? (
        <div className="w-44 animate-in fade-in-0 zoom-in-95 duration-500">{art}</div>
      ) : (
        Icon && (
          <div
            className={cn(
              "motion-float flex size-16 items-center justify-center rounded-2xl ring-1 ring-inset",
              tone === "muted" && "bg-muted text-muted-foreground ring-border",
              tone === "danger" && "bg-destructive/10 text-destructive ring-destructive/20",
              tone === "primary" && "bg-primary/10 text-primary ring-primary/20",
            )}
          >
            <Icon className="size-7" strokeWidth={1.6} />
          </div>
        )
      )}
      <div className="max-w-md space-y-1">
        <p className="text-sm font-medium text-foreground">{title}</p>
        {description && <p className="text-xs leading-relaxed text-muted-foreground">{description}</p>}
      </div>
      {action}
    </div>
  );
}

export function ErrorView({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <StateView
      art={<ErrorArt />}
      tone="danger"
      title="加载失败"
      description={message}
      action={
        <Button size="sm" variant="outline" onClick={onRetry}>
          <RefreshCw />
          重试
        </Button>
      }
    />
  );
}

export function LoadingView({ label = "正在加载…" }: { label?: string }) {
  return (
    <div className="flex flex-col items-center justify-center gap-3 py-24 text-xs text-muted-foreground">
      <Loader2 className="size-6 animate-spin text-primary" />
      {label}
    </div>
  );
}

/** 页面顶部的“刷新失败”横条：已有内容时出错，不替换内容 */
export function InlineError({ message }: { message: string }) {
  return (
    <div
      role="alert"
      className="flex shrink-0 items-center gap-2 border-b border-destructive/20 bg-destructive/8 px-4 py-1.5 text-xs text-destructive"
    >
      <CircleAlert className="size-3.5 shrink-0" />
      <span className="truncate">刷新失败：{message}</span>
    </div>
  );
}
