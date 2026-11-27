import type { CSSProperties, ReactNode } from "react";
import { cn } from "@/lib/utils";

/**
 * 自绘插画：空状态、出错、欢迎页用。
 * 主角是一朵带表情的云「小云」。颜色全部走主题变量，深浅色主题都能用；
 * 动画类（illus-*）定义在 index.css 的「插画」一节，系统减少动态效果时自动停掉。
 */

type Mood = "happy" | "sad" | "confused" | "sleepy" | "dizzy" | "wow";

/** 云朵轮廓，坐标范围约 12..113 × 11..72，眼睛中心在 x=64 */
const CLOUD = "M34 72H92A20 20 0 0 0 95 32.3A28 28 0 0 0 42 28A22 22 0 0 0 34 72Z";

const delay = (s: number): CSSProperties => ({ animationDelay: `${s}s` });

function Art({
  label,
  viewBox = "0 0 200 150",
  className,
  children,
}: {
  label: string;
  viewBox?: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    <svg
      viewBox={viewBox}
      role="img"
      aria-label={label}
      fill="none"
      className={cn("h-auto w-full overflow-visible select-none", className)}
    >
      {children}
    </svg>
  );
}

function Ground({ cx = 100, cy = 138, rx = 56 }: { cx?: number; cy?: number; rx?: number }) {
  return <ellipse className="illus-shadow fill-foreground/6" cx={cx} cy={cy} rx={rx} ry={5} />;
}

function Sparkle({ x, y, size = 5, d = 0, className }: { x: number; y: number; size?: number; d?: number; className?: string }) {
  const s = size;
  return (
    <path
      className={cn("illus-twinkle", className ?? "fill-primary/50")}
      style={delay(d)}
      d={`M${x} ${y - s}Q${x} ${y} ${x + s} ${y}Q${x} ${y} ${x} ${y + s}Q${x} ${y} ${x - s} ${y}Q${x} ${y} ${x} ${y - s}Z`}
    />
  );
}

function Drop({ x, y, d = 0 }: { x: number; y: number; d?: number }) {
  return (
    <path
      className="illus-rain fill-sky-400/55"
      style={delay(d)}
      d={`M${x} ${y}q4 6 0 9q-4 -3 0 -9Z`}
    />
  );
}

/** 抓着边缘的小手 */
function Hand({ x, y }: { x: number; y: number }) {
  return (
    <>
      <circle cx={x} cy={y} r={5} className="fill-card" />
      <circle cx={x} cy={y} r={5} className="fill-primary/12 stroke-primary/55" strokeWidth={2} />
    </>
  );
}

function Mascot({
  mood = "happy",
  danger = false,
  x = 0,
  y = 0,
  scale = 1,
}: {
  mood?: Mood;
  danger?: boolean;
  x?: number;
  y?: number;
  scale?: number;
}) {
  const ink = "fill-foreground/80";
  const line = "stroke-foreground/80";

  let eyes: ReactNode;
  if (mood === "sleepy") {
    eyes = (
      <g className={line} strokeWidth={2.4} strokeLinecap="round">
        <path d="M48 50q4 3 8 0" />
        <path d="M72 50q4 3 8 0" />
      </g>
    );
  } else if (mood === "dizzy") {
    eyes = (
      <g className={line} strokeWidth={2.4} strokeLinecap="round">
        <path d="M49 46l6 6M55 46l-6 6" />
        <path d="M73 46l6 6M79 46l-6 6" />
      </g>
    );
  } else {
    const r = mood === "wow" ? 4.2 : 3.6;
    eyes = (
      <g className="illus-blink">
        <circle cx={52} cy={49} r={r} className={ink} />
        <circle cx={76} cy={49} r={r} className={ink} />
        <circle cx={53.3} cy={47.6} r={1.2} className="fill-white" />
        <circle cx={77.3} cy={47.6} r={1.2} className="fill-white" />
      </g>
    );
  }

  let mouth: ReactNode;
  switch (mood) {
    case "happy":
      mouth = <path d="M58 57q6 6 12 0" className={line} strokeWidth={2.4} strokeLinecap="round" />;
      break;
    case "sad":
      mouth = <path d="M58 61q6 -5 12 0" className={line} strokeWidth={2.4} strokeLinecap="round" />;
      break;
    case "confused":
    case "dizzy":
      mouth = (
        <path
          d="M57 59q2.3 -3 4.6 0t4.6 0t4.6 0"
          className={line}
          strokeWidth={2.2}
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      );
      break;
    case "sleepy":
      mouth = <circle cx={64} cy={59} r={2.2} className={ink} />;
      break;
    case "wow":
      mouth = <ellipse cx={64} cy={59.5} rx={3.2} ry={4.2} className={ink} />;
      break;
  }

  return (
    <g transform={`translate(${x} ${y}) scale(${scale})`}>
      <g className="illus-float">
        <path d={CLOUD} className="fill-card" />
        <path
          d={CLOUD}
          className={danger ? "fill-destructive/12 stroke-destructive/55" : "fill-primary/12 stroke-primary/55"}
          strokeWidth={2.5}
          strokeLinejoin="round"
        />
        {/* 左上角高光 */}
        <path
          d="M46 35a17 17 0 0 1 13 -9"
          className="stroke-white/70 dark:stroke-white/20"
          strokeWidth={3}
          strokeLinecap="round"
        />
        {eyes}
        <ellipse cx={44} cy={56} rx={4.5} ry={2.6} className="fill-rose-400/35" />
        <ellipse cx={84} cy={56} rx={4.5} ry={2.6} className="fill-rose-400/35" />
        {mouth}
        {mood === "confused" && <path d="M97 30q3.5 5 0 8q-3.5 -3 0 -8Z" className="fill-sky-400/60" />}
      </g>
    </g>
  );
}

/** 空文件夹：小云从文件夹里探出头 */
export function EmptyFolderArt({ className }: { className?: string }) {
  return (
    <Art label="空文件夹" className={className}>
      <Ground cy={141} rx={64} />
      <Sparkle x={28} y={44} size={6} />
      <Sparkle x={174} y={54} size={4} d={0.8} className="fill-amber-400/70" />
      <Sparkle x={160} y={26} size={5} d={1.5} />
      <path
        d="M42 76a6 6 0 0 1 6-6h28l9 10h67a6 6 0 0 1 6 6v46a6 6 0 0 1-6 6H48a6 6 0 0 1-6-6Z"
        className="fill-primary/30"
      />
      <Mascot mood="happy" x={37} y={30} />
      <path
        d="M36 98h128a4 4 0 0 1 4 4.6l-5 30a6 6 0 0 1-6 5.4H43a6 6 0 0 1-6-5.4l-5-30A4 4 0 0 1 36 98Z"
        className="fill-card"
      />
      <path
        d="M36 98h128a4 4 0 0 1 4 4.6l-5 30a6 6 0 0 1-6 5.4H43a6 6 0 0 1-6-5.4l-5-30A4 4 0 0 1 36 98Z"
        className="fill-primary/40 stroke-primary/40"
        strokeWidth={1.5}
      />
      <path d="M86 118h28" className="stroke-white/60 dark:stroke-white/25" strokeWidth={3} strokeLinecap="round" />
      <Hand x={80} y={99} />
      <Hand x={120} y={99} />
    </Art>
  );
}

/** 搜索无结果：小云拿着放大镜发愣 */
export function SearchEmptyArt({ className }: { className?: string }) {
  return (
    <Art label="没有找到" className={className}>
      <Ground cx={96} rx={60} />
      <Sparkle x={30} y={42} size={5} />
      <text
        x={150}
        y={42}
        fontSize={28}
        fontWeight={700}
        className="illus-twinkle fill-primary/60"
        style={delay(0.4)}
      >
        ?
      </text>
      <Mascot mood="confused" x={22} y={50} />
      <g className="illus-swing">
        <circle cx={146} cy={86} r={17} className="fill-primary/10 stroke-foreground/70" strokeWidth={5} />
        <path d="M136 80a11 11 0 0 1 8 -6" className="stroke-white/80 dark:stroke-white/30" strokeWidth={3} strokeLinecap="round" />
        <path d="M158 98l14 14" className="stroke-foreground/70" strokeWidth={8} strokeLinecap="round" />
      </g>
    </Art>
  );
}

/** 当前类型筛选下没有文件：漏斗里什么也没漏下来 */
export function FilterEmptyArt({ className }: { className?: string }) {
  const funnel =
    "M118 52h52a3 3 0 0 1 2.2 5L152 82v26a3 3 0 0 1-1.6 2.6l-8 4.3A2 2 0 0 1 139.5 113V82L115.8 57A3 3 0 0 1 118 52Z";
  return (
    <Art label="没有该类型的文件" className={className}>
      <Ground cx={96} rx={64} />
      <circle cx={130} cy={34} r={4} className="illus-rain fill-amber-400/70" />
      <rect x={144} y={26} width={7} height={7} rx={1.5} className="illus-rain fill-emerald-400/70" style={delay(0.5)} />
      <path d="M160 30l5 8h-10Z" className="illus-rain fill-rose-400/70" style={delay(1)} />
      <path d={funnel} className="fill-card" />
      <path d={funnel} className="fill-primary/25 stroke-primary/60" strokeWidth={2} strokeLinejoin="round" />
      <Mascot mood="confused" x={-4} y={48} scale={0.9} />
    </Art>
  );
}

/** 加载失败：小云晕了，还在打雷下雨 */
export function ErrorArt({ className }: { className?: string }) {
  return (
    <Art label="加载失败" className={className}>
      <Ground rx={50} />
      <Sparkle x={48} y={24} size={5} className="fill-amber-400/70" />
      <Sparkle x={156} y={30} size={4} d={1} className="fill-amber-400/70" />
      <Mascot mood="dizzy" danger x={37} y={18} />
      <path
        d="M104 92l-14 22h12l-6 20 22-28h-12l9-14Z"
        className="illus-flash fill-amber-400 stroke-amber-500/60"
        strokeWidth={1.5}
        strokeLinejoin="round"
      />
      <Drop x={68} y={98} />
      <Drop x={78} y={112} d={0.5} />
      <Drop x={132} y={100} d={0.9} />
      <Drop x={142} y={114} d={0.3} />
    </Art>
  );
}

/** 没有进行中的传输：小云在打盹 */
export function TransfersIdleArt({ className }: { className?: string }) {
  return (
    <Art label="没有进行中的任务" className={className}>
      <Ground rx={52} />
      <g className="illus-float" style={delay(0.6)}>
        <circle cx={34} cy={96} r={13} className="fill-primary/10" />
        <path d="M34 89v14M28 97l6 6 6-6" className="stroke-primary/60" strokeWidth={2.5} strokeLinecap="round" strokeLinejoin="round" />
      </g>
      <g className="illus-float" style={delay(1.4)}>
        <circle cx={168} cy={102} r={11} className="fill-emerald-400/15" />
        <path d="M168 108v-12M163 101l5-5 5 5" className="stroke-emerald-500/60" strokeWidth={2.5} strokeLinecap="round" strokeLinejoin="round" />
      </g>
      <Mascot mood="sleepy" x={37} y={38} />
      <g className="fill-primary/60" fontWeight={700}>
        <text x={140} y={48} fontSize={18} className="illus-zz">Z</text>
        <text x={154} y={34} fontSize={13} className="illus-zz" style={delay(0.9)}>z</text>
        <text x={165} y={24} fontSize={10} className="illus-zz" style={delay(1.8)}>z</text>
      </g>
    </Art>
  );
}

/** 还没有传输记录：一张空白的清单 */
export function HistoryEmptyArt({ className }: { className?: string }) {
  return (
    <Art label="还没有传输记录" className={className}>
      <Ground cx={96} rx={66} />
      <Sparkle x={178} y={40} size={5} />
      <Sparkle x={108} y={30} size={4} d={1.2} className="fill-amber-400/70" />
      <rect x={116} y={46} width={52} height={74} rx={8} className="fill-card stroke-border" strokeWidth={2} />
      {[66, 82, 98].map((y) => (
        <g key={y}>
          <circle cx={128} cy={y} r={4} className="fill-primary/20" />
          <path d={`M137 ${y}h21`} className="stroke-muted-foreground/25" strokeWidth={3} strokeLinecap="round" />
        </g>
      ))}
      <rect x={130} y={40} width={24} height={12} rx={4} className="fill-primary/55" />
      <Mascot mood="happy" x={-6} y={46} scale={0.9} />
    </Art>
  );
}

/** 回收站是空的：干干净净的垃圾桶 */
export function TrashEmptyArt({ className }: { className?: string }) {
  const body = "M120 72h40l-4 54a6 6 0 0 1-6 5.5h-20a6 6 0 0 1-6-5.5Z";
  return (
    <Art label="回收站是空的" className={className}>
      <Ground cx={96} rx={66} />
      <Sparkle x={108} y={54} size={5} />
      <Sparkle x={174} y={80} size={4} d={0.7} className="fill-amber-400/70" />
      <Sparkle x={152} y={40} size={6} d={1.4} />
      <path d={body} className="fill-card" />
      <path d={body} className="fill-primary/15 stroke-primary/50" strokeWidth={2} strokeLinejoin="round" />
      <path d="M132 84v36M140 84v36M148 84v36" className="stroke-primary/30" strokeWidth={2.5} strokeLinecap="round" />
      <path d="M133 62v-3a3 3 0 0 1 3-3h8a3 3 0 0 1 3 3v3" className="stroke-primary/50" strokeWidth={2.5} />
      <rect x={114} y={62} width={52} height={8} rx={4} className="fill-card" />
      <rect x={114} y={62} width={52} height={8} rx={4} className="fill-primary/25 stroke-primary/50" strokeWidth={2} />
      <Mascot mood="happy" x={-6} y={44} scale={0.9} />
    </Art>
  );
}

function FileBadge({ x, y, tint, d }: { x: number; y: number; tint: string; d: number }) {
  return (
    <g className="illus-float" style={delay(d)}>
      <rect x={x - 14} y={y - 14} width={28} height={28} rx={8} className="fill-card" />
      <rect x={x - 14} y={y - 14} width={28} height={28} rx={8} className={cn(tint, "stroke-foreground/8")} strokeWidth={1} />
      <path d={`M${x - 5} ${y - 7}h6l5 5v9h-11Z`} className="fill-white/85 dark:fill-white/60" />
    </g>
  );
}

/** 欢迎页主图：小云被各家网盘的文件环绕 */
export function WelcomeArt({ className }: { className?: string }) {
  return (
    <Art label="AllPan" viewBox="0 0 240 170" className={className}>
      <ellipse cx={120} cy={86} rx={104} ry={48} className="stroke-primary/20" strokeWidth={2} strokeDasharray="3 7" />
      <Ground cx={120} cy={156} rx={60} />
      <Sparkle x={70} y={22} size={6} />
      <Sparkle x={178} y={24} size={5} d={0.9} className="fill-amber-400/70" />
      <Sparkle x={120} y={150} size={4} d={1.6} />
      <FileBadge x={28} y={66} tint="fill-primary/30" d={0} />
      <FileBadge x={214} y={58} tint="fill-amber-400/40" d={0.7} />
      <FileBadge x={44} y={132} tint="fill-emerald-400/40" d={1.3} />
      <FileBadge x={200} y={128} tint="fill-rose-400/40" d={2} />
      <Mascot mood="happy" x={47.5} y={18} scale={1.15} />
    </Art>
  );
}
