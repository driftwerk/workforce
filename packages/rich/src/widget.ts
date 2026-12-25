// The Library's widget contract: a title and parts, each one feed's frame drawn
// by one view that names that frame's columns and never holds data. The hub
// validates a widget as it is saved (library::widget::validate) and Desk again
// as it draws one; fixtures/widgets holds the two to the same answers.

import { COLUMN_FORMATS, type ColumnFormat } from "./format";
import { MAX_COLUMNS, MAX_LABEL, MAX_SERIES, type Cell, type ChartKind, type Validated } from "./spec";

export const MAX_PARTS = 12;
export const MAX_KEY = 64;
export const MAX_HTML = 65536;
export const MAX_FILTERS = 6;

export type WidgetTone = "good" | "warn" | "bad" | "accent" | "default";
export const WIDGET_TONES: readonly WidgetTone[] = ["good", "warn", "bad", "accent", "default"];

export type FeedColumnType = "text" | "number" | "date" | "bool";

export interface FeedColumn {
  key: string;
  label: string;
  type: FeedColumnType;
}

/** A feed's data as the hub keeps it: typed columns and rows of plain cells,
 *  `cut` when the rows were cut to the limits. */
export interface FeedFrame {
  columns: FeedColumn[];
  rows: Cell[][];
  cut?: boolean;
}

export interface WidgetTableColumn {
  key: string;
  label?: string;
  format?: ColumnFormat;
  unit?: string;
}

export type WidgetView =
  | { kind: "stat"; value: string; delta?: string; tone?: string; unit?: string }
  | {
      kind: "chart";
      chart: ChartKind;
      x: string;
      y: string[];
      series_labels?: string[];
      stacked: boolean;
      horizontal: boolean;
      unit?: string;
    }
  | { kind: "table"; columns: WidgetTableColumn[] }
  | { kind: "bars"; label: string; value: string; max?: string }
  | { kind: "chips"; label: string; tone?: string }
  | { kind: "text"; text: string }
  | { kind: "stages"; name: string; state: string; order?: string }
  | { kind: "flow"; from: string; to: string; label?: string; tone?: string }
  | { kind: "agenda"; start: string; end?: string; title: string; all_day?: string; label?: string; colour?: string }
  | { kind: "timeline"; lane: string; from: string; to?: string; label?: string; state?: string; tone?: string; link?: string }
  | {
      kind: "log";
      at: string;
      text: string;
      who?: string;
      detail?: string;
      tone?: string;
      link?: string;
      filter?: string;
      filters?: string[];
    }
  | { kind: "custom"; html: string };

export type WidgetViewKind = WidgetView["kind"];

export const WIDGET_VIEW_KINDS: readonly WidgetViewKind[] = [
  "stat",
  "chart",
  "table",
  "bars",
  "chips",
  "text",
  "stages",
  "flow",
  "agenda",
  "timeline",
  "log",
  "custom",
];

export interface WidgetPart {
  feed: string;
  title?: string;
  view: WidgetView;
}

export interface WidgetSpec {
  title?: string;
  parts: WidgetPart[];
}

const CHART_KINDS: readonly ChartKind[] = ["pie", "bar", "line", "area", "scatter"];
const FEED_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export const isRecord = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);

const chars = (s: string): number => Array.from(s).length;

/** A trimmed label cut to `MAX_LABEL` characters, or nothing when there is no text. */
export function toLabel(v: unknown): string | undefined {
  if (typeof v !== "string") return undefined;
  const trimmed = v.trim();
  if (!trimmed) return undefined;
  const all = Array.from(trimmed);
  return all.length > MAX_LABEL ? all.slice(0, MAX_LABEL - 1).join("") + "…" : trimmed;
}

const KEY = new RegExp(`^[A-Za-z0-9_]{1,${MAX_KEY}}$`);

/** A column key as feeds make them: letters, digits and _ only. */
export const isKey = (v: unknown): v is string => typeof v === "string" && KEY.test(v);

class Refusal {
  constructor(readonly error: string) {}
}

/** Refuses what is being read, saying why: `validated` answers with it. */
export function refuse(error: string): never {
  throw new Refusal(error);
}

/** What `read` makes, or the first refusal it met. */
export function validated<T>(read: () => T): Validated<T> {
  try {
    return { ok: true, spec: read() };
  } catch (e) {
    if (e instanceof Refusal) return { ok: false, error: e.error };
    throw e;
  }
}

/** One part's view, read field by field; a refusal says which part and why. */
function readView(at: string, view: unknown): WidgetView {
  if (!isRecord(view) || !WIDGET_VIEW_KINDS.includes(view.kind as WidgetViewKind)) {
    return refuse(`${at}: its view's kind must be one of ${WIDGET_VIEW_KINDS.join(", ")}`);
  }
  const kind = view.kind as WidgetViewKind;
  const article = /^[aeiou]/.test(kind) ? "an" : "a";
  const column = (field: string): string =>
    isKey(view[field]) ? (view[field] as string) : refuse(`${at}: ${article} ${kind} view needs "${field}", the key of a column`);
  const maybeColumn = (field: string): string | undefined => {
    const v = view[field];
    if (v === undefined || v === null) return undefined;
    return isKey(v) ? v : refuse(`${at}: "${field}" must be the key of a column`);
  };
  const shaped = <T extends object>(fields: T): T =>
    Object.fromEntries(Object.entries(fields).filter(([, v]) => v !== undefined)) as T;
  switch (kind) {
    case "stat":
      return shaped({ kind, value: column("value"), delta: maybeColumn("delta"), tone: maybeColumn("tone"), unit: toLabel(view.unit) });
    case "chart":
      return readChart(at, view, column("x"));
    case "table":
      return { kind, columns: readTableColumns(at, view.columns) };
    case "bars":
      return shaped({ kind, label: column("label"), value: column("value"), max: maybeColumn("max") });
    case "chips":
      return shaped({ kind, label: column("label"), tone: maybeColumn("tone") });
    case "text":
      return { kind, text: column("text") };
    case "stages":
      return shaped({ kind, name: column("name"), state: column("state"), order: maybeColumn("order") });
    case "flow":
      return shaped({ kind, from: column("from"), to: column("to"), label: maybeColumn("label"), tone: maybeColumn("tone") });
    case "agenda":
      return shaped({
        kind,
        start: column("start"),
        end: maybeColumn("end"),
        title: column("title"),
        all_day: maybeColumn("all_day"),
        label: maybeColumn("label"),
        colour: maybeColumn("colour"),
      });
    case "timeline":
      return shaped({
        kind,
        lane: column("lane"),
        from: column("from"),
        to: maybeColumn("to"),
        label: maybeColumn("label"),
        state: maybeColumn("state"),
        tone: maybeColumn("tone"),
        link: maybeColumn("link"),
      });
    case "log": {
      const filter = maybeColumn("filter");
      return shaped({
        kind,
        at: column("at"),
        text: column("text"),
        who: maybeColumn("who"),
        detail: maybeColumn("detail"),
        tone: maybeColumn("tone"),
        link: maybeColumn("link"),
        filter,
        filters: readFilters(at, filter, view.filters),
      });
    }
    case "custom": {
      const html = view.html;
      if (typeof html !== "string" || !html.trim()) return refuse(`${at}: a custom view needs its "html"`);
      if (chars(html) > MAX_HTML) return refuse(`${at}: a custom view's html is at most ${MAX_HTML} characters`);
      return { kind, html };
    }
  }
}

function readChart(at: string, view: Record<string, unknown>, x: string): WidgetView {
  const chart = view.chart;
  if (typeof chart !== "string" || !CHART_KINDS.includes(chart as ChartKind)) {
    return refuse(`${at}: "chart" must be one of ${CHART_KINDS.join(", ")}`);
  }
  const y = view.y;
  if (!Array.isArray(y) || y.length === 0 || !y.every(isKey)) {
    return refuse(`${at}: a chart view needs "y", the keys of the columns it plots`);
  }
  if (y.length > MAX_SERIES) return refuse(`${at}: a chart plots at most ${MAX_SERIES} columns`);
  if (chart === "pie" && y.length !== 1) return refuse(`${at}: a pie chart plots one column`);
  const given = view.series_labels;
  let series_labels: string[] | undefined;
  if (given !== undefined && given !== null) {
    const labels = Array.isArray(given) ? given.map(toLabel) : [];
    if (labels.length !== y.length || labels.some((l) => l === undefined)) {
      return refuse(`${at}: "series_labels" must give one label for each column in "y"`);
    }
    series_labels = labels as string[];
  }
  const unit = toLabel(view.unit);
  return {
    kind: "chart",
    chart: chart as ChartKind,
    x,
    y: y as string[],
    ...(series_labels ? { series_labels } : {}),
    stacked: view.stacked === true && chart !== "pie" && chart !== "scatter",
    horizontal: view.horizontal === true && chart === "bar",
    ...(unit ? { unit } : {}),
  };
}

function readFilters(at: string, filter: string | undefined, given: unknown): string[] | undefined {
  const none = given === undefined || given === null;
  if (none) return filter === undefined ? undefined : refuse(`${at}: "filter" goes with "filters", the labels it offers`);
  if (filter === undefined) return refuse(`${at}: "filters" goes with "filter", the column each row's filter is in`);
  const labels = Array.isArray(given) ? given.map(toLabel) : [];
  if (labels.length === 0 || labels.length > MAX_FILTERS || labels.some((l) => l === undefined)) {
    return refuse(`${at}: "filters" must list 1 to ${MAX_FILTERS} labels`);
  }
  if (new Set(labels).size !== labels.length) return refuse(`${at}: "filters" names each label once`);
  return labels as string[];
}

function readTableColumns(at: string, columns: unknown): WidgetTableColumn[] {
  if (!Array.isArray(columns) || columns.length === 0) {
    return refuse(`${at}: a table view needs "columns", the columns it shows`);
  }
  if (columns.length > MAX_COLUMNS) return refuse(`${at}: a table shows at most ${MAX_COLUMNS} columns`);
  return columns.map((c, i) => {
    const given: Record<string, unknown> = isRecord(c) ? c : { key: c };
    if (!isKey(given.key)) return refuse(`${at}: table column ${i + 1} needs the key of a column`);
    const label = toLabel(given.label);
    const format = COLUMN_FORMATS.find((f) => f === given.format);
    const unit = toLabel(given.unit);
    return {
      key: given.key,
      ...(label ? { label } : {}),
      ...(format ? { format } : {}),
      ...(unit ? { unit } : {}),
    };
  });
}

function readPart(part: unknown, index: number): WidgetPart {
  const at = `part ${index + 1}`;
  if (!isRecord(part)) return refuse(`${at} must be an object`);
  if (typeof part.feed !== "string" || !FEED_ID.test(part.feed)) {
    return refuse(`${at} needs "feed", the id of the feed it shows`);
  }
  const title = toLabel(part.title);
  return { feed: part.feed.toLowerCase(), ...(title ? { title } : {}), view: readView(at, part.view) };
}

/** `value` read as a widget; a refusal throws, for a reader that goes on to
 *  read more of it. */
export function readWidget(value: unknown): WidgetSpec {
  if (!isRecord(value)) return refuse("a widget is a JSON object");
  const parts = value.parts;
  if (!Array.isArray(parts) || parts.length === 0) return refuse('a widget needs "parts", at least one');
  if (parts.length > MAX_PARTS) return refuse(`a widget has at most ${MAX_PARTS} parts`);
  const title = toLabel(value.title);
  return { ...(title ? { title } : {}), parts: parts.map(readPart) };
}

export const validateWidget = (value: unknown): Validated<WidgetSpec> => validated(() => readWidget(value));

const named = (...keys: (string | undefined)[]): string[] => keys.filter((k): k is string => k !== undefined);

/** The keys of the columns a view reads from its feed's frame. */
export function viewColumns(view: WidgetView): string[] {
  switch (view.kind) {
    case "stat":
      return named(view.value, view.delta, view.tone);
    case "chart":
      return [view.x, ...view.y];
    case "table":
      return view.columns.map((c) => c.key);
    case "bars":
      return named(view.label, view.value, view.max);
    case "chips":
      return named(view.label, view.tone);
    case "text":
      return [view.text];
    case "stages":
      return named(view.name, view.state, view.order);
    case "flow":
      return named(view.from, view.to, view.label, view.tone);
    case "agenda":
      return named(view.start, view.title, view.end, view.all_day, view.label, view.colour);
    case "timeline":
      return named(view.lane, view.from, view.to, view.label, view.state, view.tone, view.link);
    case "log":
      return named(view.at, view.text, view.who, view.detail, view.tone, view.link, view.filter);
    case "custom":
      return [];
  }
}

/** The feeds a widget reads, each once, in the order its parts name them. */
export const widgetFeeds = (spec: WidgetSpec): string[] => [...new Set(spec.parts.map((p) => p.feed))];

export const toneOf = (v: Cell | undefined): WidgetTone =>
  WIDGET_TONES.find((t) => t === v) ?? "default";
