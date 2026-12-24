// A Library widget's parts, each its feed's frame drawn by its view in the
// host's theme. Stats, bars, chips and text are drawn here, a remote image in
// a feed's text only ever as a link; charts, tables and diagrams by the rich
// blocks' own renderers, loaded as they are needed, and custom code in its
// sandbox. An app's table parts can have their rows picked or acted on. The
// widget's header is the host's to draw.

import { lazy, Suspense, useMemo, type ReactNode } from "react";

import type { RichFeatures } from "./fence";
import { RemoteImagesAsLinks } from "./host";
import { retryImport } from "./lazyRetry";
import { RichMarkdown } from "./RichMarkdown";
import { MAX_ROWS } from "./spec";
import type { FeedFrame, WidgetPart, WidgetSpec } from "./widget";
import { WfCustom } from "./WfCustom";
import type { Picking } from "./WfPickTable";
import { showPart, type BarShown, type ChipShown, type Shown, type StatShown } from "./widgetViews";

const WfChart = lazy(() => retryImport(() => import("./WfChart")));
const WfTable = lazy(() => retryImport(() => import("./WfTable")));
const WfDiagram = lazy(() => retryImport(() => import("./WfDiagram")));
const WfPickTable = lazy(() => retryImport(() => import("./WfPickTable")));

const NO_BLOCKS: RichFeatures = {
  tables: false,
  charts: false,
  forms: false,
  maps: false,
  diagrams: false,
  images: false,
  learning: false,
  excalidraw: false,
};

function Note({ children }: { children: ReactNode }) {
  return <p className="wf-widget-note">{children}</p>;
}

function Loading({ label }: { label: string }) {
  return (
    <div className="wf-widget-loading" role="status">
      {label}
    </div>
  );
}

export function WfStat({ stat }: { stat: StatShown }) {
  return (
    <div className={`wf-stat tone-${stat.tone}`}>
      <div className="wf-stat-value">{stat.value}</div>
      {stat.delta !== undefined && <div className="wf-stat-delta">{stat.delta}</div>}
    </div>
  );
}

export function WfBars({ bars }: { bars: readonly BarShown[] }) {
  return (
    <ul className="wf-bars">
      {bars.map((bar, i) => (
        <li key={i} className="wf-bar">
          <span className="wf-bar-label">{bar.label}</span>
          <span className="wf-bar-value">{bar.value}</span>
          <span className="wf-bar-track" aria-hidden="true">
            <span className="wf-bar-fill" style={{ width: `${Math.round(bar.share * 100)}%` }} />
          </span>
        </li>
      ))}
    </ul>
  );
}

export function WfChips({ chips }: { chips: readonly ChipShown[] }) {
  return (
    <ul className="wf-chips">
      {chips.map((chip, i) => (
        <li key={i} className={`wf-chip tone-${chip.tone}`}>
          {chip.label}
        </li>
      ))}
    </ul>
  );
}

interface Around {
  part: WidgetPart;
  frames: Readonly<Record<string, FeedFrame | undefined>>;
  picking?: Picking;
}

function Drawn({ shown, around }: { shown: Shown; around: Around }) {
  switch (shown.kind) {
    case "waiting":
      return <Loading label="Waiting for its data…" />;
    case "missing":
      return <Note>This widget needs the column ‘{shown.column}’, which its feed no longer has.</Note>;
    case "empty":
      return <Note>Its feed has nothing to show right now.</Note>;
    case "custom":
      return <WfCustom html={shown.html} frames={around.frames} title={around.part.title} />;
    case "broken":
      return <Note>This part can’t be drawn: {shown.error}.</Note>;
    case "stat":
      return <WfStat stat={shown.stat} />;
    case "bars":
      return <WfBars bars={shown.bars} />;
    case "chips":
      return <WfChips chips={shown.chips} />;
    case "text":
      return (
        <div className="wf-widget-text">
          <RemoteImagesAsLinks>
            <RichMarkdown text={shown.text} features={NO_BLOCKS} />
          </RemoteImagesAsLinks>
        </div>
      );
    case "chart":
      return (
        <Suspense fallback={<Loading label="Preparing chart…" />}>
          <WfChart spec={shown.spec} />
        </Suspense>
      );
    case "table":
      return (
        <Suspense fallback={<Loading label="Preparing table…" />}>
          {around.picking ? (
            <WfPickTable spec={shown.spec} picking={around.picking} />
          ) : (
            <WfTable spec={shown.spec} />
          )}
        </Suspense>
      );
    case "diagram":
      return (
        <Suspense fallback={<Loading label="Preparing diagram…" />}>
          <WfDiagram spec={shown.spec} excalidraw={false} />
        </Suspense>
      );
  }
}

const noteOf = (shown: Shown): string | undefined => ("note" in shown ? shown.note : undefined);

function Part(around: Around) {
  const { part, frames } = around;
  const frame = frames[part.feed];
  const shown = useMemo(() => showPart(part.view, frame), [part.view, frame]);
  const note = noteOf(shown);
  return (
    <section className={`wf-widget-part wf-widget-${part.view.kind}`} aria-label={part.title}>
      {part.title && <div className="wf-widget-part-title">{part.title}</div>}
      <Drawn shown={shown} around={around} />
      {note && <Note>{note}</Note>}
      {frame?.cut && <Note>Showing the first {MAX_ROWS.toLocaleString("en-GB")} rows.</Note>}
    </section>
  );
}

/** `spec`'s parts, each drawn from its feed's frame in `frames` (by feed id),
 *  or saying why it can't be yet; a table part in `picks` (by its place,
 *  counted from 0) with its rows to pick or act on. */
export function WfWidget({
  spec,
  frames,
  picks,
}: {
  spec: WidgetSpec;
  frames: Readonly<Record<string, FeedFrame | undefined>>;
  picks?: Readonly<Record<number, Picking | undefined>>;
}) {
  return (
    <div className="wf-widget">
      {spec.parts.map((part, i) => (
        <Part key={i} part={part} frames={frames} picking={picks?.[i]} />
      ))}
    </div>
  );
}
