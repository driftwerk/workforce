// A Library widget's parts, each its feed's frame drawn by its view in the
// host's theme. Stats, bars, chips and text are drawn here, a remote image in
// a feed's text only ever as a link; charts, tables and diagrams by the rich
// blocks' own renderers, loaded as they are needed, and custom code in its
// sandbox. An app's table parts can have their rows picked or acted on. The
// widget's header is the host's to draw.

import { lazy, Suspense, useEffect, useMemo, useState, type ReactNode } from "react";

import type { RichFeatures } from "./fence";
import { RemoteImagesAsLinks } from "./host";
import { retryImport } from "./lazyRetry";
import { RichMarkdown } from "./RichMarkdown";
import { MAX_ROWS } from "./spec";
import type { FeedFrame, WidgetPart, WidgetSpec } from "./widget";
import { WfCustom } from "./WfCustom";
import type { Picking } from "./WfPickTable";
import {
  MINUTE_MS,
  showPart,
  viewerZone,
  type AgendaDay,
  type BarShown,
  type ChipShown,
  type LegendKey,
  type LogDay,
  type Shown,
  type StatShown,
  type TimelineLane,
  type TimelineTick,
} from "./widgetViews";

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

export function WfAgenda({ days, next }: { days: readonly AgendaDay[]; next?: string }) {
  return (
    <div className="wf-agenda">
      {next && <p className="wf-agenda-next">{next}</p>}
      {days.map((day) => (
        <section key={day.day} className="wf-agenda-day" aria-label={day.name}>
          <div className="wf-agenda-day-name">{day.name}</div>
          <ul className="wf-agenda-rows">
            {day.rows.map((row, i) => (
              <li key={i} className={row.past ? "wf-agenda-row is-past" : "wf-agenda-row"}>
                <span className={row.colour === null ? "wf-agenda-dot" : `wf-agenda-dot series-${row.colour}`} aria-hidden="true" />
                <span className="wf-agenda-time">{row.time}</span>
                <span className="wf-agenda-title">{row.title}</span>
                {row.label !== undefined && <span className="wf-agenda-label">{row.label}</span>}
              </li>
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}

/** A link's host opener, when the host gives one. */
export type Open = (link: string) => void;

/** `children` as a button that opens `link`, when there's both; else as
 *  they are, in `className`. */
function Opens({ link, open, className, children }: { link?: string; open?: Open; className: string; children: ReactNode }) {
  return link && open ? (
    <button type="button" className={`${className} wf-opens`} onClick={() => open(link)}>
      {children}
    </button>
  ) : (
    <span className={className}>{children}</span>
  );
}

export function WfTimeline({
  lanes,
  ticks,
  now,
  legend,
  open,
}: {
  lanes: readonly TimelineLane[];
  ticks: readonly TimelineTick[];
  now: string;
  legend: readonly LegendKey[];
  open?: Open;
}) {
  return (
    <div className="wf-timeline">
      <div className="wf-timeline-legend" aria-hidden="true">
        {legend.map((k) => (
          <span key={k.state} className={`wf-timeline-key tone-${k.tone}`}>
            {k.state}
          </span>
        ))}
      </div>
      <div className="wf-timeline-lanes">
        {lanes.map((lane) => (
          <div key={lane.key} className="wf-timeline-row">
            <Opens link={lane.link} open={open} className="wf-timeline-name">
              {lane.label}
            </Opens>
            <div className="wf-timeline-lane" role="group" aria-label={lane.label}>
              {lane.spans.map((span, i) => (
                <span
                  key={i}
                  className={`wf-timeline-span tone-${span.tone}`}
                  style={{ left: `${span.left}%`, width: `${span.width}%` }}
                  title={span.said}
                  aria-label={span.said}
                  role="img"
                />
              ))}
              <span className="wf-timeline-now" aria-hidden="true" />
            </div>
          </div>
        ))}
      </div>
      <div className="wf-timeline-axis" aria-hidden="true">
        <span />
        <div className="wf-timeline-ticks">
          {ticks.map((t) => (
            <span key={t.time} style={{ left: `${t.left}%` }}>
              {t.time}
            </span>
          ))}
          <span className="wf-timeline-now-label">now {now}</span>
        </div>
      </div>
    </div>
  );
}

export function WfLog({
  days,
  filters,
  filter,
  onFilter,
  open,
}: {
  days: readonly LogDay[];
  filters?: readonly string[];
  filter: string | null;
  onFilter: (filter: string | null) => void;
  open?: Open;
}) {
  const options = filters ? [null, ...filters] : [];
  const chosen = filter !== null && filters?.includes(filter) ? filter : null;
  return (
    <div className="wf-log">
      {options.length > 0 && (
        <div className="wf-log-filters" role="group" aria-label="Show">
          {options.map((o) => (
            <button key={o ?? ""} type="button" aria-pressed={o === chosen} onClick={() => onFilter(o)}>
              {o ?? "All"}
            </button>
          ))}
        </div>
      )}
      {days.length === 0 ? (
        <Note>Nothing here right now.</Note>
      ) : (
        <ol className="wf-log-days">
          {days.map((day) => (
            <li key={day.day} className="wf-log-day">
              {day.name !== "Today" && <div className="wf-log-day-name">{day.name}</div>}
              <ol className="wf-log-entries">
                {day.entries.map((e, i) => (
                  <li key={i} className={`wf-log-entry tone-${e.tone}`}>
                    <span className="wf-log-time">{e.time}</span>
                    <span className="wf-log-dot" aria-hidden="true" />
                    <Opens link={e.link} open={open} className="wf-log-text">
                      <span className="wf-log-line">
                        {e.who !== undefined && <b>{e.who} </b>}
                        {e.text}
                      </span>
                      {e.detail !== undefined && <span className="wf-log-detail">{e.detail}</span>}
                    </Opens>
                  </li>
                ))}
              </ol>
            </li>
          ))}
        </ol>
      )}
    </div>
  );
}

/** The time now, moving on each minute while `ticking`. */
function useMinute(ticking: boolean): number {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!ticking) return;
    const timer = setInterval(() => setNow(Date.now()), MINUTE_MS);
    return () => clearInterval(timer);
  }, [ticking]);
  return now;
}

interface Around {
  part: WidgetPart;
  frames: Readonly<Record<string, FeedFrame | undefined>>;
  picking?: Picking;
  open?: Open;
}

interface Filtering {
  filter: string | null;
  onFilter: (filter: string | null) => void;
}

function Drawn({ shown, around, filtering }: { shown: Shown; around: Around; filtering: Filtering }) {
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
    case "agenda":
      return <WfAgenda days={shown.days} next={shown.next} />;
    case "timeline":
      return <WfTimeline lanes={shown.lanes} ticks={shown.ticks} now={shown.now} legend={shown.legend} open={around.open} />;
    case "log":
      return <WfLog days={shown.days} filters={shown.filters} filter={filtering.filter} onFilter={filtering.onFilter} open={around.open} />;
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

const TIMED: ReadonlySet<WidgetPart["view"]["kind"]> = new Set(["agenda", "timeline"]);

const noteOf = (shown: Shown): string | undefined => ("note" in shown ? shown.note : undefined);

function Part(around: Around) {
  const { part, frames } = around;
  const frame = frames[part.feed];
  const now = useMinute(TIMED.has(part.view.kind));
  const [filter, onFilter] = useState<string | null>(null);
  const shown = useMemo(() => showPart(part.view, frame, { now, zone: viewerZone() }, filter), [part.view, frame, now, filter]);
  const note = noteOf(shown);
  return (
    <section className={`wf-widget-part wf-widget-${part.view.kind}`} aria-label={part.title}>
      {part.title && <div className="wf-widget-part-title">{part.title}</div>}
      <Drawn shown={shown} around={around} filtering={{ filter, onFilter }} />
      {note && <Note>{note}</Note>}
      {frame?.cut && <Note>Showing the first {MAX_ROWS.toLocaleString("en-GB")} rows.</Note>}
    </section>
  );
}

/** `spec`'s parts, each drawn from its feed's frame in `frames` (by feed id),
 *  or saying why it can't be yet; a table part in `picks` (by its place,
 *  counted from 0) with its rows to pick or act on. A part's links open
 *  through `open`, and aren't links without it. */
export function WfWidget({
  spec,
  frames,
  picks,
  open,
}: {
  spec: WidgetSpec;
  frames: Readonly<Record<string, FeedFrame | undefined>>;
  picks?: Readonly<Record<number, Picking | undefined>>;
  open?: Open;
}) {
  return (
    <div className="wf-widget">
      {spec.parts.map((part, i) => (
        <Part key={i} part={part} frames={frames} picking={picks?.[i]} open={open} />
      ))}
    </div>
  );
}
