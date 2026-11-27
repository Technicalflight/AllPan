import {
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
  type SyntheticEvent,
} from "react";
import { Loader2, Maximize, Minimize, Pause, Play, Volume1, Volume2, VolumeX } from "lucide-react";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";

/** 视频播放时鼠标不动多久后收起控制栏 */
const IDLE_DELAY = 2500;

function formatTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "0:00";
  const total = Math.floor(seconds);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = String(total % 60).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${s}` : `${m}:${s}`;
}

/** 自绘的进度条 / 音量条：点击或拖动定位，方向键微调 */
function Track({
  value,
  max,
  buffered,
  label,
  valueText,
  onChange,
  className,
}: {
  value: number;
  max: number;
  buffered?: number;
  label: string;
  valueText?: string;
  onChange: (value: number) => void;
  className?: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const ratio = max > 0 ? Math.min(Math.max(value / max, 0), 1) : 0;

  function seek(e: ReactPointerEvent) {
    const rect = ref.current?.getBoundingClientRect();
    if (!rect || rect.width === 0 || max <= 0) return;
    onChange(Math.min(Math.max((e.clientX - rect.left) / rect.width, 0), 1) * max);
  }

  function onKeyDown(e: ReactKeyboardEvent) {
    const step = max / 20;
    const next = { ArrowRight: value + step, ArrowUp: value + step, ArrowLeft: value - step, ArrowDown: value - step, Home: 0, End: max }[
      e.key
    ];
    if (next === undefined || max <= 0) return;
    e.preventDefault();
    onChange(Math.min(Math.max(next, 0), max));
  }

  return (
    <div
      ref={ref}
      role="slider"
      tabIndex={0}
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={max}
      aria-valuenow={value}
      aria-valuetext={valueText}
      className={cn("group/track relative flex h-4 cursor-pointer touch-none items-center outline-none", className)}
      onPointerDown={(e) => {
        e.currentTarget.setPointerCapture(e.pointerId);
        seek(e);
      }}
      onPointerMove={(e) => e.currentTarget.hasPointerCapture(e.pointerId) && seek(e)}
      onKeyDown={onKeyDown}
    >
      <div className="relative h-1 w-full overflow-hidden rounded-full bg-current/20 transition-[height] group-hover/track:h-1.5 group-focus-visible/track:h-1.5">
        {buffered != null && max > 0 && (
          <div className="absolute inset-y-0 left-0 bg-current/25" style={{ width: `${Math.min(buffered / max, 1) * 100}%` }} />
        )}
        <div className="absolute inset-y-0 left-0 bg-primary" style={{ width: `${ratio * 100}%` }} />
      </div>
      <div
        className="absolute size-3 -translate-x-1/2 rounded-full bg-primary opacity-0 shadow ring-2 ring-white/80 transition-opacity group-hover/track:opacity-100 group-focus-visible/track:opacity-100"
        style={{ left: `${ratio * 100}%` }}
      />
    </div>
  );
}

/**
 * 替代浏览器自带的 controls：播放/暂停、进度（含缓冲）、时间、音量，视频另有全屏和闲置时收起控制栏。
 * children 在音频模式下显示在控制栏上方（比如文件图标）。
 */
export function MediaPlayer({
  kind,
  src,
  onError,
  children,
}: {
  kind: "video" | "audio";
  src: string;
  onError: () => void;
  children?: ReactNode;
}) {
  const mediaRef = useRef<HTMLMediaElement | null>(null);
  const boxRef = useRef<HTMLDivElement>(null);
  const idleTimer = useRef<number | undefined>(undefined);
  const [playing, setPlaying] = useState(false);
  const [waiting, setWaiting] = useState(true);
  const [time, setTime] = useState(0);
  const [duration, setDuration] = useState(0);
  const [buffered, setBuffered] = useState(0);
  const [volume, setVolume] = useState(1);
  const [muted, setMuted] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [idle, setIdle] = useState(false);
  const video = kind === "video";

  useEffect(() => {
    const onChange = () => setFullscreen(document.fullscreenElement === boxRef.current);
    document.addEventListener("fullscreenchange", onChange);
    return () => {
      document.removeEventListener("fullscreenchange", onChange);
      window.clearTimeout(idleTimer.current);
    };
  }, []);

  function toggle() {
    const el = mediaRef.current;
    if (!el) return;
    if (el.paused || el.ended) void el.play().catch(() => {});
    else el.pause();
  }

  function seek(seconds: number) {
    const el = mediaRef.current;
    if (!el) return;
    el.currentTime = seconds;
    setTime(seconds);
  }

  function changeVolume(next: number) {
    const el = mediaRef.current;
    if (!el) return;
    el.volume = next;
    el.muted = next === 0;
  }

  function toggleMute() {
    const el = mediaRef.current;
    if (!el) return;
    // 音量拖到 0 后再取消静音，恢复到一个能听见的音量
    if (el.muted || el.volume === 0) {
      el.muted = false;
      if (el.volume === 0) el.volume = 0.5;
    } else {
      el.muted = true;
    }
  }

  function toggleFullscreen() {
    if (document.fullscreenElement) void document.exitFullscreen().catch(() => {});
    else void boxRef.current?.requestFullscreen().catch(() => {});
  }

  function wake() {
    setIdle(false);
    window.clearTimeout(idleTimer.current);
    idleTimer.current = window.setTimeout(() => setIdle(true), IDLE_DELAY);
  }

  const events = {
    onPlay: () => setPlaying(true),
    onPause: () => setPlaying(false),
    onEnded: () => setPlaying(false),
    onWaiting: () => setWaiting(true),
    onCanPlay: () => setWaiting(false),
    onPlaying: () => setWaiting(false),
    onTimeUpdate: (e: SyntheticEvent<HTMLMediaElement>) => setTime(e.currentTarget.currentTime),
    onDurationChange: (e: SyntheticEvent<HTMLMediaElement>) => setDuration(e.currentTarget.duration || 0),
    onProgress: (e: SyntheticEvent<HTMLMediaElement>) => {
      const ranges = e.currentTarget.buffered;
      setBuffered(ranges.length ? ranges.end(ranges.length - 1) : 0);
    },
    onVolumeChange: (e: SyntheticEvent<HTMLMediaElement>) => {
      setVolume(e.currentTarget.volume);
      setMuted(e.currentTarget.muted);
    },
    onError,
  };

  const silent = muted || volume === 0;
  const VolumeIcon = silent ? VolumeX : volume < 0.5 ? Volume1 : Volume2;
  const tone = video ? "text-white hover:bg-white/15 hover:text-white aria-expanded:bg-white/15" : undefined;

  const controls = (
    <div className="grid w-full gap-1">
      <Track
        label="播放进度"
        value={time}
        max={duration}
        buffered={buffered}
        valueText={`${formatTime(time)} / ${formatTime(duration)}`}
        onChange={seek}
      />
      <div className="flex items-center gap-1">
        <Button type="button" size="icon-sm" variant="ghost" className={tone} aria-label={playing ? "暂停" : "播放"} onClick={toggle}>
          {playing ? <Pause className="fill-current" /> : <Play className="fill-current" />}
        </Button>
        <span className={cn("text-xs tabular-nums", video ? "text-white/85" : "text-muted-foreground")}>
          {formatTime(time)} / {formatTime(duration)}
        </span>
        <div className="flex-1" />
        <Button type="button" size="icon-sm" variant="ghost" className={tone} aria-label={silent ? "取消静音" : "静音"} onClick={toggleMute}>
          <VolumeIcon />
        </Button>
        <Track label="音量" value={silent ? 0 : volume} max={1} onChange={changeVolume} className="w-20" />
        {video && (
          <Button
            type="button"
            size="icon-sm"
            variant="ghost"
            className={cn(tone, "ml-1")}
            aria-label={fullscreen ? "退出全屏" : "全屏"}
            onClick={toggleFullscreen}
          >
            {fullscreen ? <Minimize /> : <Maximize />}
          </Button>
        )}
      </div>
    </div>
  );

  if (!video) {
    return (
      <div className="flex flex-col items-center gap-4 rounded-lg border bg-muted/40 p-6">
        {children}
        <audio
          ref={(el) => {
            mediaRef.current = el;
          }}
          src={src}
          autoPlay
          className="hidden"
          {...events}
        />
        {controls}
      </div>
    );
  }

  const hideControls = playing && idle;
  return (
    <div
      ref={boxRef}
      className={cn(
        "relative overflow-hidden bg-black text-white",
        fullscreen ? "flex items-center" : "rounded-lg border",
        hideControls && "cursor-none",
      )}
      onPointerMove={wake}
      onPointerLeave={() => playing && setIdle(true)}
    >
      <video
        ref={(el) => {
          mediaRef.current = el;
        }}
        src={src}
        autoPlay
        playsInline
        className={cn("block w-full", fullscreen ? "h-full object-contain" : "aspect-video")}
        onClick={toggle}
        onDoubleClick={toggleFullscreen}
        {...events}
      />
      {waiting && (
        <Loader2 className="pointer-events-none absolute inset-0 m-auto size-8 animate-spin text-white/80" />
      )}
      {!playing && !waiting && (
        <button
          type="button"
          aria-label="播放"
          onClick={toggle}
          className="absolute inset-0 m-auto flex size-14 items-center justify-center rounded-full bg-black/50 text-white backdrop-blur-sm transition-colors outline-none hover:bg-black/65 focus-visible:ring-3 focus-visible:ring-white/50"
        >
          <Play className="ml-0.5 size-6 fill-current" />
        </button>
      )}
      <div
        className={cn(
          "absolute inset-x-0 bottom-0 bg-linear-to-t from-black/75 via-black/35 to-transparent px-3 pt-10 pb-2 transition-opacity duration-200",
          hideControls && "pointer-events-none opacity-0",
        )}
      >
        {controls}
      </div>
    </div>
  );
}
