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
  | { kind: "diagram"; spec: FlowSpec; note?: string };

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

/** What `view` shows of `frame`: nothing while it has no data, which column
 *  it lacks when its feed no longer gives one, else what to draw. */
export function showPart(view: WidgetView, frame: FeedFrame | undefined): Shown {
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
  }
}
