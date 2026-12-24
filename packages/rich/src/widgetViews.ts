// What one widget part shows, worked out from its view and its feed's frame
// alone: the stat, the bars, the chart or table spec, the diagram. The
// renderers only draw what this decides, so every case is testable here.

import { formatNumber } from "./format";
import {
  MAX_EDGES,
  MAX_NODES,
  MAX_POINTS,
  validateChart,
  validateDiagram,
  type Cell,
  type ChartSeries,
  type ChartSpec,
  type DiagramNode,
  type FlowSpec,
  type InlineTableSpec,
} from "./spec";
import { toneOf, viewColumns, type FeedFrame, type WidgetTone, type WidgetView } from "./widget";

export const MAX_LIST = 50;

export interface StatShown {
  value: string;
  delta?: string;
  tone: WidgetTone;
}

export interface BarShown {
  label: string;
  value: string;
  share: number;
}

export interface ChipShown {
  label: string;
  tone: WidgetTone;
}

export interface AgendaRow {
  time: string;
  title: string;
  label?: string;
  /** Its calendar colour slot, 1–8, or null for the accent. */
  colour: number | null;
  past: boolean;
}

export interface AgendaDay {
  /** The day, YYYY-MM-DD. */
  day: string;
  name: string;
  rows: AgendaRow[];
}

/** When an agenda is drawn: the instant and the viewer's time zone. */
export interface Moment {
  now: number;
  zone: string;
}

export type Shown =
  | { kind: "waiting" }
  | { kind: "missing"; column: string }
  | { kind: "empty" }
  | { kind: "custom"; html: string }
  | { kind: "broken"; error: string }
  | { kind: "stat"; stat: StatShown }
  | { kind: "chart"; spec: ChartSpec; note?: string }
  | { kind: "table"; spec: InlineTableSpec }
  | { kind: "bars"; bars: BarShown[]; note?: string }
  | { kind: "chips"; chips: ChipShown[]; note?: string }
  | { kind: "text"; text: string }
  | { kind: "diagram"; spec: FlowSpec; note?: string }
  | { kind: "agenda"; days: AgendaDay[]; next?: string; note?: string };

type Row = (key: string) => Cell;

const toNumber = (cell: Cell): number | null => {
  if (typeof cell === "number" && Number.isFinite(cell)) return cell;
  if (typeof cell === "string" && cell.trim() !== "") {
    const n = Number(cell);
    return Number.isFinite(n) ? n : null;
  }
  return null;
};

const text = (cell: Cell, unit?: string): string => {
  if (cell === null) return "–";
  if (typeof cell === "number") return formatNumber(cell, { unit });
  if (typeof cell === "boolean") return cell ? "Yes" : "No";
  return cell;
};

const firstOf = (rows: readonly Row[], cap: number, what: string): string | undefined =>
  rows.length > cap ? `Showing the first ${cap} ${what}.` : undefined;

function stat(view: Extract<WidgetView, { kind: "stat" }>, row: Row): StatShown {
  const delta = view.delta === undefined ? null : row(view.delta);
  const change = toNumber(delta);
  return {
    value: text(row(view.value), view.unit),
    ...(delta === null
      ? {}
      : { delta: typeof delta === "number" && change !== null ? `${change > 0 ? "+" : ""}${formatNumber(change, { unit: view.unit })}` : text(delta) }),
    tone: view.tone === undefined ? "default" : toneOf(row(view.tone)),
  };
}

function chart(view: Extract<WidgetView, { kind: "chart" }>, rows: readonly Row[], labelOf: (key: string) => string): Shown {
  const taken = rows.slice(0, MAX_POINTS);
  const name = (key: string, i: number) => view.series_labels?.[i] ?? labelOf(key);
  const series: ChartSeries[] =
    view.chart === "scatter"
      ? view.y.map((key, i) => ({
          name: name(key, i),
          data: taken.flatMap((row) => {
            const x = toNumber(row(view.x));
            const y = toNumber(row(key));
            return x === null || y === null ? [] : [[x, y] as [number, number]];
          }),
        }))
      : view.y.map((key, i) => ({ name: name(key, i), data: taken.map((row) => toNumber(row(key)) ?? 0) }));
  const validated = validateChart({
    kind: view.chart,
    ...(view.chart === "scatter" ? {} : { labels: taken.map((row) => String(row(view.x) ?? "")) }),
    series,
    stacked: view.stacked,
    horizontal: view.horizontal,
    x_label: labelOf(view.x),
    unit: view.unit,
  });
  if (!validated.ok) return { kind: "broken", error: validated.error };
  const note = firstOf(rows, MAX_POINTS, "rows");
  return { kind: "chart", spec: validated.spec, ...(note ? { note } : {}) };
}

function table(view: Extract<WidgetView, { kind: "table" }>, frame: FeedFrame, rows: readonly Row[]): InlineTableSpec {
  const typeOf = (key: string) => frame.columns.find((c) => c.key === key)?.type;
  return {
    mode: "inline",
    columns: view.columns.map((c) => ({
      key: c.key,
      label: c.label ?? frame.columns.find((f) => f.key === c.key)?.label ?? c.key,
      ...(typeOf(c.key) === "number" ? { align: "right" as const } : {}),
      ...(c.format ? { format: c.format } : {}),
      ...(c.unit ? { unit: c.unit } : {}),
    })),
    rows: rows.map((row) => view.columns.map((c) => row(c.key))),
  };
}

function bars(view: Extract<WidgetView, { kind: "bars" }>, rows: readonly Row[]): Shown {
  const taken = rows.slice(0, MAX_LIST);
  const values = taken.map((row) => toNumber(row(view.value)) ?? 0);
  const largest = Math.max(0, ...values);
  const note = firstOf(rows, MAX_LIST, "rows");
  return {
    kind: "bars",
    bars: taken.map((row, i) => {
      const max = view.max === undefined ? largest : (toNumber(row(view.max)) ?? largest);
      return {
        label: text(row(view.label)),
        value: text(row(view.value)),
        share: max > 0 ? Math.min(Math.max(values[i] / max, 0), 1) : 0,
      };
    }),
    ...(note ? { note } : {}),
  };
}

function chips(view: Extract<WidgetView, { kind: "chips" }>, rows: readonly Row[]): Shown {
  const labelled = rows.filter((row) => row(view.label) !== null);
  const note = firstOf(labelled, MAX_LIST, "rows");
  return {
    kind: "chips",
    chips: labelled.slice(0, MAX_LIST).map((row) => ({
      label: text(row(view.label)),
      tone: view.tone === undefined ? "default" : toneOf(row(view.tone)),
    })),
    ...(note ? { note } : {}),
  };
}

const STAGE_TONES: Readonly<Record<string, WidgetTone>> = {
  passed: "good",
  running: "accent",
  failed: "bad",
  waiting: "default",
};

const compareCells = (a: Cell, b: Cell): number => {
  const [x, y] = [toNumber(a), toNumber(b)];
  if (x !== null && y !== null) return x - y;
  if (a === null || b === null) return a === null ? (b === null ? 0 : 1) : -1;
  return String(a).localeCompare(String(b));
};

function diagram(nodes: DiagramNode[], edges: { from: string; to: string; label?: string }[], note?: string): Shown {
  const validated = validateDiagram({ kind: "flow", direction: "right", nodes, edges });
  if (!validated.ok || validated.spec.kind !== "flow") {
    return { kind: "broken", error: validated.ok ? "it isn't a flow" : validated.error };
  }
  return { kind: "diagram", spec: validated.spec, ...(note ? { note } : {}) };
}

function stages(view: Extract<WidgetView, { kind: "stages" }>, rows: readonly Row[]): Shown {
  const order = view.order;
  const sorted = order === undefined ? [...rows] : [...rows].sort((a, b) => compareCells(a(order), b(order)));
  const taken = sorted.filter((row) => row(view.name) !== null).slice(0, MAX_NODES);
  const nodes: DiagramNode[] = taken.map((row, i) => {
    const state = String(row(view.state) ?? "").trim();
    return {
      id: `s${i}`,
      label: state ? `${text(row(view.name))} (${state})` : text(row(view.name)),
      shape: "box",
      tone: STAGE_TONES[state.toLowerCase()] ?? "default",
    };
  });
  const edges = nodes.slice(1).map((node, i) => ({ from: nodes[i].id, to: node.id }));
  return diagram(nodes, edges, firstOf(sorted, MAX_NODES, "stages"));
}

function flow(view: Extract<WidgetView, { kind: "flow" }>, rows: readonly Row[]): Shown {
  const linked = rows.filter((row) => row(view.from) !== null && row(view.to) !== null);
  const { nodes, edges } = linked.reduce<{ nodes: DiagramNode[]; edges: { from: string; to: string; label?: string }[] }>(
    (graph, row) => {
      if (graph.edges.length === MAX_EDGES) return graph;
      const ends = [text(row(view.from)), text(row(view.to))];
      const fresh = ends.filter((name, i) => ends.indexOf(name) === i && !graph.nodes.some((n) => n.label === name));
      if (graph.nodes.length + fresh.length > MAX_NODES) return graph;
      const tone = view.tone === undefined ? "default" : toneOf(row(view.tone));
      const nodes = [
        ...graph.nodes.map((n) => (n.label === ends[1] && view.tone !== undefined ? { ...n, tone } : n)),
        ...fresh.map((name, i) => ({
          id: `n${graph.nodes.length + i}`,
          label: name,
          shape: "box" as const,
          tone: name === ends[1] ? tone : ("default" as const),
        })),
      ];
      const id = (name: string) => nodes.find((n) => n.label === name)!.id;
      const label = view.label === undefined ? null : row(view.label);
      return {
        nodes,
        edges: [...graph.edges, { from: id(ends[0]), to: id(ends[1]), ...(label === null ? {} : { label: text(label) }) }],
      };
    },
    { nodes: [], edges: [] },
  );
  return diagram(nodes, edges, edges.length < linked.length ? `Showing the first ${edges.length} links.` : undefined);
}

const DAY_MS = 86_400_000;
const MINUTE_MS = 60_000;

/** A date cell as an instant: an ISO string, or seconds or milliseconds
 *  since 1970 as the hub reads them. */
const instant = (cell: Cell): number | null => {
  if (typeof cell === "number" && Number.isFinite(cell)) return Math.abs(cell) >= 1e11 ? cell : cell * 1000;
  if (typeof cell !== "string") return null;
  const ms = Date.parse(cell);
  return Number.isFinite(ms) ? ms : null;
};

const dayKey = (ms: number): string => new Date(ms).toISOString().slice(0, 10);

const zoned = (zone: string) => {
  const parts = new Intl.DateTimeFormat("en-GB", {
    timeZone: zone,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });
  return (ms: number): { day: string; time: string } => {
    const p = Object.fromEntries(parts.formatToParts(ms).map((x) => [x.type, x.value]));
    return { day: `${p.year}-${p.month}-${p.day}`, time: `${p.hour}:${p.minute}` };
  };
};

const SHORT_DAY = new Intl.DateTimeFormat("en-GB", { weekday: "short", day: "numeric", month: "short", timeZone: "UTC" });
const nextDay = (day: string): string => dayKey(Date.parse(`${day}T00:00:00Z`) + DAY_MS);

interface Happening {
  start: number;
  end: number;
  allDay: boolean;
  /** Its first and last days, YYYY-MM-DD; an all-day event's floating. */
  first: string;
  title: string;
  label?: string;
  colour: number | null;
}

const minutes = (n: number): string => `${n} minute${n === 1 ? "" : "s"}`;

function agenda(view: Extract<WidgetView, { kind: "agenda" }>, rows: readonly Row[], at: Moment): Shown {
  const local = zoned(at.zone);
  const today = local(at.now).day;
  const tomorrow = nextDay(today);
  const happenings = rows.flatMap((row): Happening[] => {
    const start = instant(row(view.start));
    const title = row(view.title);
    if (start === null || title === null) return [];
    const allDay = view.all_day !== undefined && row(view.all_day) === true;
    const given = view.end === undefined ? null : instant(row(view.end));
    const end = given !== null && given > start ? given : start + (allDay ? DAY_MS : 0);
    const colour = view.colour === undefined ? null : toNumber(row(view.colour));
    const label = view.label === undefined ? null : row(view.label);
    return [
      {
        start,
        end,
        allDay,
        first: allDay ? dayKey(start) : local(start).day,
        title: text(title),
        ...(label === null ? {} : { label: text(label) }),
        colour: colour !== null && Number.isInteger(colour) && colour >= 1 && colour <= 8 ? colour : null,
      },
    ];
  });
  if (happenings.length === 0) return { kind: "empty" };
  const over = (h: Happening): boolean => (h.allDay ? dayKey(h.end) <= today : h.end <= at.now);
  const dayOf = (h: Happening): string => (h.first < today && !over(h) ? today : h.first);
  const ordered = [...happenings].sort(
    (a, b) =>
      dayOf(a).localeCompare(dayOf(b)) || Number(b.allDay) - Number(a.allDay) || a.start - b.start || a.title.localeCompare(b.title),
  );
  const taken = ordered.slice(0, MAX_LIST);
  const nameOf = (day: string): string =>
    day === today ? "Today" : day === tomorrow ? "Tomorrow" : SHORT_DAY.format(Date.parse(`${day}T00:00:00Z`)).replace(/,/g, "");
  const days = taken.reduce<AgendaDay[]>((grouped, h) => {
    const day = dayOf(h);
    const row: AgendaRow = {
      time: h.allDay ? "All day" : h.end > h.start ? `${local(h.start).time}–${local(h.end).time}` : local(h.start).time,
      title: h.title,
      ...(h.label === undefined ? {} : { label: h.label }),
      colour: h.colour,
      past: over(h),
    };
    const last = grouped[grouped.length - 1];
    return last?.day === day ? [...grouped.slice(0, -1), { ...last, rows: [...last.rows, row] }] : [...grouped, { day, name: nameOf(day), rows: [row] }];
  }, []);
  const timed = ordered.filter((h) => !h.allDay);
  const coming = timed.find((h) => h.start > at.now);
  const note = firstOf(rows, MAX_LIST, "events");
  return { kind: "agenda", days, ...(coming ? { next: nextLine(coming, timed, at, local, today, nameOf) } : {}), ...(note ? { note } : {}) };
}

function nextLine(
  next: Happening,
  timed: readonly Happening[],
  at: Moment,
  local: ReturnType<typeof zoned>,
  today: string,
  nameOf: (day: string) => string,
): string {
  const { day, time } = local(next.start);
  const when = day === today ? `at ${time}` : `${day === nextDay(today) ? "tomorrow" : `on ${nameOf(day)}`} at ${time}`;
  const wait = Math.ceil((next.start - at.now) / MINUTE_MS);
  const soon = wait <= 60 ? `, in ${minutes(wait)}` : "";
  const clash = timed.find((h) => h !== next && h.start < next.end && h.end > next.start);
  const overlap = clash ? ` It overlaps ${clash.title} by ${minutes(Math.round((Math.min(clash.end, next.end) - Math.max(clash.start, next.start)) / MINUTE_MS))}.` : "";
  return `Next: ${next.title} ${when}${soon}.${overlap}`;
}

export const viewerZone = (): string => Intl.DateTimeFormat().resolvedOptions().timeZone;

/** What `view` shows of `frame`: nothing while it has no data, which column
 *  it lacks when its feed no longer gives one, else what to draw. An agenda
 *  is drawn as of `at`. */
export function showPart(view: WidgetView, frame: FeedFrame | undefined, at: Moment = { now: Date.now(), zone: viewerZone() }): Shown {
  if (view.kind === "custom") return { kind: "custom", html: view.html };
  if (!frame) return { kind: "waiting" };
  const missing = viewColumns(view).find((key) => !frame.columns.some((c) => c.key === key));
  if (missing !== undefined) return { kind: "missing", column: missing };
  const index = new Map(frame.columns.map((c, i) => [c.key, i]));
  const rows: Row[] = frame.rows.map((cells) => (key) => cells[index.get(key)!] ?? null);
  if (rows.length === 0) return { kind: "empty" };
  const labelOf = (key: string) => frame.columns.find((c) => c.key === key)?.label ?? key;
  switch (view.kind) {
    case "stat":
      return { kind: "stat", stat: stat(view, rows[0]) };
    case "chart":
      return chart(view, rows, labelOf);
    case "table":
      return { kind: "table", spec: table(view, frame, rows) };
    case "bars":
      return bars(view, rows);
    case "chips":
      return chips(view, rows);
    case "text":
      return { kind: "text", text: String(rows[0](view.text) ?? "") };
    case "stages":
      return stages(view, rows);
    case "flow":
      return flow(view, rows);
    case "agenda":
      return agenda(view, rows, at);
  }
}
