import { useState, type ComponentProps } from "react";
import { Eye, EyeOff } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";

/**
 * 密码 / 令牌输入框：secret 为 true 时遮住内容，右侧自绘"显示/隐藏"按钮，
 * 替代 Edge/WebView2 自带的眼睛按钮（已在全局样式里隐藏）。secret 为 false 时就是普通输入框。
 */
export function SecretInput({
  secret = false,
  className,
  ...props
}: Omit<ComponentProps<"input">, "type"> & { secret?: boolean }) {
  const [visible, setVisible] = useState(false);
  if (!secret) return <Input type="text" className={className} {...props} />;
  return (
    <div className="relative">
      <Input type={visible ? "text" : "password"} className={cn("pr-9", className)} {...props} />
      <Button
        type="button"
        size="icon-sm"
        variant="ghost"
        aria-label={visible ? "隐藏内容" : "显示内容"}
        aria-pressed={visible}
        disabled={props.disabled}
        className="absolute top-1/2 right-0.5 size-7 -translate-y-1/2 text-muted-foreground"
        onClick={() => setVisible((v) => !v)}
      >
        {visible ? <EyeOff /> : <Eye />}
      </Button>
    </div>
  );
}
