import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

/** 悬停多久后显示，和系统提示框的节奏接近 */
const SHOW_DELAY = 500;
/** 提示框和元素之间的间距 */
const GAP = 6;
/** 提示框离窗口边缘至少留这么多 */
const MARGIN = 8;

interface Tip {
  text: string;
  rect: DOMRect;
}

/**
 * 接管整个应用里的 title 属性：悬停时先把 title 摘下来（WebView 就不会弹系统提示框），
 * 换成和 Tooltip 组件同样外观的自绘提示，移开后再放回去。组件里照常写 title 即可，
 * 读屏软件不靠悬停，读到的仍是原来的 title。
 */
export function GlobalTooltip() {
  const [tip, setTip] = useState<Tip | null>(null);

  useEffect(() => {
    let target: HTMLElement | null = null;
    let timer: number | undefined;

    function dismiss() {
      window.clearTimeout(timer);
      setTip(null);
    }

    /** 把 title 放回去；悬停期间 React 写回了新的 title 就以新的为准 */
    function release() {
      dismiss();
      if (target) {
        const text = target.dataset.tip;
        delete target.dataset.tip;
        if (text != null && !target.hasAttribute("title")) target.setAttribute("title", text);
      }
      target = null;
    }

    /** 当前元素的 title 被重新渲染写回时再摘一次 */
    function strip(el: HTMLElement) {
      const text = el.getAttribute("title");
      if (text == null) return;
      el.removeAttribute("title");
      el.dataset.tip = text;
    }

    function capture(el: HTMLElement) {
      release();
      strip(el);
      target = el;
      const text = el.dataset.tip ?? "";
      if (!text.trim()) return;
      timer = window.setTimeout(() => {
        if (target === el && el.isConnected) setTip({ text, rect: el.getBoundingClientRect() });
      }, SHOW_DELAY);
    }

    function onOver(e: PointerEvent) {
      const node = e.target instanceof Element ? e.target : null;
      if (!node) return;
      const titled = node.closest<HTMLElement>("[title]:not(iframe)");
      if (target?.contains(node)) {
        // 还在当前元素里：里层另有 title 就换过去，否则只处理被写回的 title
        if (titled && titled !== target && target.contains(titled)) capture(titled);
        else strip(target);
        return;
      }
      if (titled) capture(titled);
      else release();
    }

    function onOut(e: PointerEvent) {
      // 移出窗口
      if (!e.relatedTarget) release();
    }

    document.addEventListener("pointerover", onOver);
    document.addEventListener("pointerout", onOut);
    // 点击、滚动、按键时收起提示，但不放回 title，免得系统提示框紧接着冒出来
    document.addEventListener("pointerdown", dismiss, true);
    document.addEventListener("wheel", dismiss, { capture: true, passive: true });
    document.addEventListener("keydown", dismiss, true);
    window.addEventListener("blur", release);
    return () => {
      release();
      document.removeEventListener("pointerover", onOver);
      document.removeEventListener("pointerout", onOut);
      document.removeEventListener("pointerdown", dismiss, true);
      document.removeEventListener("wheel", dismiss, true);
      document.removeEventListener("keydown", dismiss, true);
      window.removeEventListener("blur", release);
    };
  }, []);

  return tip ? <Bubble key={`${tip.text}:${tip.rect.x}:${tip.rect.y}`} tip={tip} /> : null;
}

function Bubble({ tip }: { tip: Tip }) {
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);

  // 先隐藏着量出尺寸，再决定放在元素上方还是下方
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const { width, height } = el.getBoundingClientRect();
    const r = tip.rect;
    let top = r.top - height - GAP;
    if (top < MARGIN) top = r.bottom + GAP;
    const left = Math.min(Math.max(r.left + r.width / 2 - width / 2, MARGIN), window.innerWidth - width - MARGIN);
    setPos({ left, top });
  }, [tip]);

  return createPortal(
    <div
      ref={ref}
      role="tooltip"
      style={{ left: pos?.left ?? 0, top: pos?.top ?? 0, visibility: pos ? undefined : "hidden" }}
      className="pointer-events-none fixed z-[100] max-w-xs rounded-md bg-foreground px-3 py-1.5 text-xs break-words whitespace-pre-line text-background shadow-md"
    >
      {tip.text}
    </div>,
    document.body,
  );
}
