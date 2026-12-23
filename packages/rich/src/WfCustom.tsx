// A widget part drawn by the agent's own HTML and script, in a sandbox: an
// iframe with scripts but no origin of its own, so it can't reach the host's
// storage, sign-in or DOM, and a policy that lets it load nothing from the
// network. It is drawn from the host's custom frame page when it has one
// (a page's srcdoc frame runs under the page's own policy), else from srcdoc.
// Once drawn it says so and is sent its feeds' frames and the theme's colours,
// and it may send back one thing: how tall it is.

import { useEffect, useMemo, useRef, useState } from "react";

import { useHost } from "./host";
import { CATEGORICAL, SEQUENTIAL } from "./palette";
import { useThemeVersion } from "./theme";
import type { FeedFrame } from "./widget";
export const CUSTOM_POLICY =
  "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:; base-uri 'none'; form-action 'none'";
const MIN_HEIGHT = 24;
const MAX_HEIGHT = 4000;
const FIRST_HEIGHT = 160;

/** The theme tokens a custom part is sent, as CSS variables. */
export const CUSTOM_TOKENS: readonly string[] = [
  "--rich-text",
  "--rich-muted",
  "--rich-border",
  "--rich-bg",
  "--rich-surface",
  "--rich-field",
  "--rich-accent",
  "--rich-accent-text",
  "--rich-good",
  "--rich-warn",
  "--rich-bad",
  "--rich-font",
  ...CATEGORICAL.map((_, i) => `--rich-series-${i + 1}`),
  ...SEQUENTIAL.map((_, i) => `--rich-seq-${i + 1}`),
];

// Puts the theme it's sent on its root, tells the host it's drawn, and its
// height whenever that changes.
const PRELUDE = `(() => {
  const root = document.documentElement;
  addEventListener("message", (e) => {
    const theme = e.source === parent && e.data && e.data.theme;
    if (theme) for (const k of Object.keys(theme)) if (k.startsWith("--rich-")) root.style.setProperty(k, String(theme[k]));
  });
  const tell = () => parent.postMessage({ height: Math.ceil(root.scrollHeight) }, "*");
  new ResizeObserver(tell).observe(root);
  addEventListener("load", tell);
  parent.postMessage({ ready: "drawn" }, "*");
})();`;

/** The document a custom part's `html` is drawn in. */
export const customDocument = (html: string): string =>
  `<!doctype html><html><head><meta charset="utf-8">` +
  `<meta http-equiv="Content-Security-Policy" content="${CUSTOM_POLICY}">` +
  `<style>html,body{margin:0;background:transparent;color:var(--rich-text);font:13px/1.45 var(--rich-font)}</style>` +
  `<script>${PRELUDE}</script></head><body>${html}</body></html>`;

const clamped = (height: unknown): number | undefined =>
  typeof height === "number" && Number.isFinite(height)
    ? Math.min(MAX_HEIGHT, Math.max(MIN_HEIGHT, Math.ceil(height)))
    : undefined;

function themeOf(at: Element | null): Record<string, string> {
  if (!at) return {};
  const style = getComputedStyle(at);
  return Object.fromEntries(
    CUSTOM_TOKENS.map((t) => [t, style.getPropertyValue(t).trim()]).filter(([, v]) => v !== ""),
  );
}

export function WfCustom({
  html,
  frames,
  title,
}: {
  html: string;
  frames: Readonly<Record<string, FeedFrame | undefined>>;
  title?: string;
}) {
  const frame = useRef<HTMLIFrameElement>(null);
  const { customFrame } = useHost();
  const [drawn, setDrawn] = useState(false);
  const [height, setHeight] = useState(FIRST_HEIGHT);
  const themeVersion = useThemeVersion();
  const doc = useMemo(() => customDocument(html), [html]);

  useEffect(() => {
    setDrawn(false);
    const heard = (e: MessageEvent) => {
      const at = frame.current;
      if (!at?.contentWindow || e.source !== at.contentWindow) return;
      const said = (e.data ?? {}) as { ready?: unknown; height?: unknown };
      if (said.ready === "page" && customFrame) at.contentWindow.postMessage({ html: doc }, "*");
      if (said.ready === "drawn") setDrawn(true);
      const next = clamped(said.height);
      if (next !== undefined) setHeight(next);
    };
    window.addEventListener("message", heard);
    return () => window.removeEventListener("message", heard);
  }, [doc, customFrame]);

  useEffect(() => {
    const at = frame.current;
    if (!drawn || !at?.contentWindow) return;
    at.contentWindow.postMessage({ frames, theme: themeOf(at.parentElement) }, "*");
  }, [drawn, frames, themeVersion]);

  return (
    <iframe
      key={customFrame ? doc : undefined}
      ref={frame}
      className="wf-custom"
      title={title ?? "Made with custom code"}
      sandbox="allow-scripts"
      referrerPolicy="no-referrer"
      {...(customFrame ? { src: customFrame } : { srcDoc: doc })}
      style={{ height }}
    />
  );
}
