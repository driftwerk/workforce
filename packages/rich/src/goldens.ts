// The shared golden corpus: the specs whose layout both implementations must
// agree on, byte for byte.
//
// The TypeScript engine is the reference — it is the shipped one — so the
// fixtures under fixtures/diagrams/ are GENERATED from it (`npm run goldens`)
// and the Rust port is written against them. Invariants alone would not do this
// job: two layouts can each be internally correct, satisfy every invariant, and
// still draw different pictures for the same spec.
//
// Metrics are fixed here so both sides lay out at identical text sizes; nothing
// about the real font matters to the comparison.

import type { LayoutMetrics } from "./diagramLayout";

export const GOLDEN_METRICS: LayoutMetrics = { charWidth: 7, lineHeight: 16 };

export const GOLDEN_CASES: { name: string; spec: Record<string, unknown> }[] = [
  {
    name: "flow-pipeline",
    spec: {
      kind: "flow",
      title: "Order pipeline",
      nodes: [
        { id: "in", label: "Order received", shape: "round" },
        { id: "chk", label: "Stock available?", shape: "diamond" },
        { id: "pick", label: "Pick and pack", group: "Warehouse" },
        { id: "bo", label: "Backorder", group: "Warehouse", tone: "warn" },
        { id: "inv", label: "Raise invoice", group: "Finance" },
        { id: "done", label: "Notify customer", shape: "round" },
      ],
      edges: [
        { from: "in", to: "chk" },
        { from: "chk", to: "pick", label: "yes" },
        { from: "chk", to: "bo", label: "no" },
        { from: "pick", to: "inv" },
        { from: "inv", to: "done" },
        { from: "bo", to: "done" },
      ],
    },
  },
  {
    name: "flow-cycle",
    spec: {
      kind: "flow",
      nodes: [
        { id: "a", label: "Draft" },
        { id: "b", label: "Review" },
        { id: "c", label: "Publish" },
      ],
      edges: [
        { from: "a", to: "b" },
        { from: "b", to: "c" },
        { from: "c", to: "a", label: "rework" },
      ],
    },
  },
  {
    name: "flow-spanning-edge",
    spec: {
      kind: "flow",
      nodes: [
        { id: "a", label: "One" },
        { id: "b", label: "Two" },
        { id: "c", label: "Three" },
        { id: "d", label: "Four" },
      ],
      edges: [
        { from: "a", to: "b" },
        { from: "b", to: "c" },
        { from: "c", to: "d" },
        { from: "a", to: "d", label: "skip" },
      ],
    },
  },
  {
    name: "flow-hint-honoured",
    spec: {
      kind: "flow",
      nodes: [
        { id: "a", label: "Alpha" },
        { id: "b", label: "Beta" },
        { id: "c", label: "Gamma", at: [0, 3] },
      ],
      edges: [{ from: "a", to: "b" }],
    },
  },
  {
    name: "flow-hint-ignored",
    spec: {
      kind: "flow",
      nodes: [
        { id: "a", label: "Alpha" },
        { id: "b", label: "Beta", at: [0, 0] },
      ],
      edges: [{ from: "a", to: "b" }],
    },
  },
  {
    name: "flow-dropped-endpoint",
    spec: {
      kind: "flow",
      nodes: [
        { id: "a", label: "Alpha" },
        { id: "b", label: "Beta" },
      ],
      edges: [
        { from: "a", to: "b" },
        { from: "a", to: "ghost" },
      ],
    },
  },
  {
    name: "flow-lane-cap",
    spec: {
      kind: "flow",
      nodes: ["One", "Two", "Three", "Four", "Five", "Six", "Seven"].map((g, i) => ({
        id: `n${i}`,
        label: `${g} team`,
        group: g,
      })),
      edges: [0, 1, 2, 3, 4, 5].map((i) => ({ from: `n${i}`, to: `n${i + 1}` })),
    },
  },
  {
    name: "flow-right",
    spec: {
      kind: "flow",
      direction: "right",
      nodes: [
        { id: "a", label: "Intake", shape: "round" },
        { id: "b", label: "Assess", shape: "diamond" },
        { id: "c", label: "Store", shape: "cylinder" },
      ],
      edges: [
        { from: "a", to: "b" },
        { from: "b", to: "c", style: "dashed", arrow: "both" },
      ],
    },
  },
  {
    name: "flow-self-edge",
    spec: {
      kind: "flow",
      nodes: [
        { id: "a", label: "Poll" },
        { id: "b", label: "Done" },
      ],
      edges: [
        { from: "a", to: "a", label: "retry" },
        { from: "a", to: "b" },
      ],
    },
  },
  {
    name: "sequence-refund",
    spec: {
      kind: "sequence",
      title: "Refund request",
      participants: [
        { id: "c", label: "Customer" },
        { id: "a", label: "Agent" },
        { id: "p", label: "Payments" },
      ],
      steps: [
        { from: "c", to: "a", label: "Requests refund" },
        { from: "a", to: "p", label: "Check eligibility" },
        { from: "p", to: "a", label: "Eligible", style: "dashed" },
        { from: "a", to: "a", label: "Records note", note: "Logged against the account for audit" },
        { from: "a", to: "c", label: "Refund confirmed" },
        { from: "a", to: "nobody" },
      ],
    },
  },
];

// The chart corpus pins validation, not drawing: the Rust renderer draws its
// own SVG, but which specs it accepts, how it normalises them and how it
// rejects the rest must match `validateChart` exactly — error text included.
export const CHART_GOLDEN_CASES: { name: string; input: unknown }[] = [
  {
    name: "bar-grouped",
    input: {
      kind: "bar",
      title: "Signups by plan",
      labels: ["Free", "Pro", "Team"],
      series: [
        { name: "March", data: [420, 180, 60] },
        { name: "April", data: [510, 220, 90] },
      ],
    },
  },
  {
    name: "bar-stacked-horizontal",
    input: {
      kind: "bar",
      stacked: true,
      horizontal: true,
      unit: "£",
      x_label: "Region",
      y_label: "Revenue",
      labels: ["North", "South"],
      series: [{ data: [1200.5, 800] }, { data: [300, -50] }],
    },
  },
  {
    name: "line-two-series",
    input: {
      kind: "line",
      labels: ["Jan", "Feb", "Mar"],
      series: [
        { name: "Leads", data: [12, 18, 25] },
        { name: "Won", data: [3, 5, 9] },
      ],
    },
  },
  {
    name: "area-stacked-unlabelled",
    input: { kind: "area", stacked: true, series: [{ data: [1, 2] }, { data: [2, 3, 4] }] },
  },
  {
    name: "pie-basic",
    input: {
      kind: "pie",
      title: "Ticket status",
      labels: ["Open", "Pending", "Closed"],
      series: [{ data: [14, 8, 52] }],
    },
  },
  {
    name: "pie-flags-scoped",
    input: {
      kind: "pie",
      labels: ["a"],
      series: [{ data: [1] }],
      stacked: true,
      horizontal: true,
    },
  },
  {
    name: "scatter-drops-labels",
    input: {
      kind: "scatter",
      labels: ["ignored"],
      stacked: true,
      series: [{ name: "A", data: [[2019, 5], ["2020", "7.5"]] }],
    },
  },
  {
    name: "numeric-strings-and-cell-labels",
    input: {
      kind: "bar",
      title: "  ",
      labels: [2024, 2.5, true, null, "x"],
      series: [{ data: ["42", " 7 ", "1e3", 0, -1.25] }],
    },
  },
  {
    name: "javascript-number-coercions",
    input: {
      kind: "bar",
      series: [{ name: 42, data: ["0x10", "0b11", "0o17", "+5", ".5", "5.", "1E2"] }],
    },
  },
  {
    name: "javascript-label-text",
    input: {
      kind: "line",
      labels: [1e21, 1e-7, -0, 0.1, 123456789012345680000, 1e-6, 1.5e300],
      series: [{ name: "  ", data: [1, 2, 3, 4, 5, 6, 7] }],
    },
  },
  { name: "error-boolean-data", input: { kind: "bar", series: [{ data: [true] }] } },
  { name: "error-hex-with-sign", input: { kind: "bar", series: [{ data: ["-0x10"] }] } },
  {
    name: "error-empty-labels-on-bars",
    input: { kind: "bar", labels: [], series: [{ data: [1] }] },
  },
  { name: "error-not-an-object", input: "nope" },
  { name: "error-unknown-kind", input: { kind: "donut", series: [{ data: [1] }] } },
  { name: "error-empty-series", input: { kind: "bar", series: [] } },
  { name: "error-series-shape", input: { kind: "bar", series: [{ data: 5 }] } },
  { name: "error-series-no-data", input: { kind: "bar", series: [{ data: [] }] } },
  {
    name: "error-too-many-series",
    input: { kind: "bar", series: Array.from({ length: 9 }, () => ({ data: [1] })) },
  },
  {
    name: "error-too-many-points",
    input: { kind: "line", series: [{ data: Array(1001).fill(1) }] },
  },
  { name: "error-non-numeric", input: { kind: "bar", series: [{ data: [1, "nope"] }] } },
  { name: "error-labels-null", input: { kind: "bar", labels: null, series: [{ data: [1] }] } },
  {
    name: "error-labels-not-cells",
    input: { kind: "bar", labels: [{ a: 1 }], series: [{ data: [1] }] },
  },
  {
    name: "error-pie-series-count",
    input: { kind: "pie", labels: ["a"], series: [{ data: [1] }, { data: [2] }] },
  },
  { name: "error-pie-labels-missing", input: { kind: "pie", series: [{ data: [1] }] } },
  {
    name: "error-pie-labels-mismatch",
    input: { kind: "pie", labels: ["a", "b"], series: [{ data: [1] }] },
  },
  {
    name: "error-series-labels-mismatch",
    input: { kind: "line", labels: ["a", "b"], series: [{ data: [1, 2] }, { data: [1] }] },
  },
  {
    name: "error-scatter-not-pairs",
    input: { kind: "scatter", series: [{ data: [[1, 2], [3]] }] },
  },
  {
    name: "error-scatter-not-numeric",
    input: { kind: "scatter", series: [{ data: [[1, "x"]] }] },
  },
];

// The widget corpus: what the Library's validators accept, how they normalise
// it, and the words they refuse with. fixtures/widgets is generated from these.
const FEED = "6f1c2a9e-3b4d-4e5f-8a7b-1c2d3e4f5a6b";
const OTHER_FEED = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
const LONG = "A title that runs on far longer than any label a widget will ever show, past the limit";

export const WIDGET_GOLDEN_CASES: { name: string; input: unknown }[] = [
  {
    name: "chart-bar-cashflow",
    input: {
      title: "Cash in and out, last 6 months",
      parts: [
        {
          feed: FEED,
          view: { kind: "chart", chart: "bar", x: "month", y: ["in", "out"], series_labels: ["Money in", "Money out"] },
        },
      ],
    },
  },
  {
    name: "chart-flags-normalised",
    input: {
      parts: [
        { feed: FEED, view: { kind: "chart", chart: "pie", x: "category", y: ["spent"], stacked: true, horizontal: true } },
        { feed: FEED, view: { kind: "chart", chart: "bar", x: "at", y: ["a", "b"], stacked: true, horizontal: true, unit: " £ " } },
        { feed: FEED, view: { kind: "chart", chart: "line", x: "at", y: ["a"], stacked: "yes", horizontal: true } },
        { feed: FEED, view: { kind: "chart", chart: "scatter", x: "size", y: ["cost", "time"], stacked: true } },
      ],
    },
  },
  {
    name: "every-view",
    input: {
      title: "  Money and work  ",
      parts: [
        { feed: FEED, title: "Business account", view: { kind: "stat", value: "balance", delta: "change", tone: "mood", unit: "£" } },
        { feed: FEED, view: { kind: "table", columns: ["date", { key: "amount", label: "Amount", format: "currency", unit: "£" }, { key: "who", format: "sideways" }] } },
        { feed: FEED, view: { kind: "bars", label: "kind", value: "count", max: "limit" } },
        { feed: FEED, view: { kind: "chips", label: "theme", tone: "tone" } },
        { feed: FEED, view: { kind: "text", text: "summary" } },
        { feed: FEED, view: { kind: "stages", name: "step", state: "state", order: "position" } },
        { feed: OTHER_FEED, view: { kind: "flow", from: "from", to: "to", label: "count", tone: "tone" } },
        { feed: OTHER_FEED, view: { kind: "custom", html: "<p>Hello</p>" } },
      ],
    },
  },
  {
    name: "optionals-dropped",
    input: {
      title: "",
      extra: "ignored",
      parts: [
        { feed: FEED, title: "   ", view: { kind: "stat", value: "n", delta: null, unit: "" } },
        { feed: FEED, view: { kind: "chart", chart: "area", x: "at", y: ["a"], series_labels: null, unit: 4 } },
        { feed: FEED, view: { kind: "bars", label: "l", value: "v", colour: "red" } },
      ],
    },
  },
  {
    name: "labels-cut",
    input: {
      title: LONG,
      parts: [{ feed: FEED, title: LONG, view: { kind: "chart", chart: "line", x: "at", y: ["a"], series_labels: [LONG] } }],
    },
  },
  {
    name: "labels-counted-by-character",
    input: {
      title: "\u{1F4C8}".repeat(81),
      parts: [{ feed: FEED, view: { kind: "text", text: "summary" } }],
    },
  },
  {
    name: "labels-trimmed-as-javascript-trims",
    input: {
      title: "\u{FEFF}",
      parts: [
        { feed: FEED, title: "\u{85}", view: { kind: "stat", value: "n", unit: "\u{FEFF}£\u{FEFF}" } },
        { feed: FEED, view: { kind: "custom", html: "\u{85}" } },
      ],
    },
  },
  {
    name: "feed-id-lowercased",
    input: { parts: [{ feed: FEED.toUpperCase(), view: { kind: "text", text: "summary" } }] },
  },
  {
    name: "twelve-parts",
    input: { parts: Array.from({ length: 12 }, (_, i) => ({ feed: FEED, view: { kind: "text", text: `t${i}` } })) },
  },
  {
    name: "agenda",
    input: {
      title: "Agenda",
      parts: [
        { feed: FEED, view: { kind: "agenda", start: "start", end: "end", title: "title", all_day: "all_day", label: "calendar", colour: "colour" } },
        { feed: FEED, view: { kind: "agenda", start: "start", title: "title", end: null, location: "location" } },
      ],
    },
  },
  {
    name: "timeline",
    input: {
      title: "Today",
      parts: [
        {
          feed: FEED,
          view: { kind: "timeline", lane: "lane", from: "from", to: "to", label: "who", state: "state", tone: "tone", link: "link" },
        },
        { feed: FEED, view: { kind: "timeline", lane: "lane", from: "from", to: null, colour: "colour" } },
      ],
    },
  },
  {
    name: "log",
    input: {
      title: "Activity",
      parts: [
        {
          feed: FEED,
          view: {
            kind: "log",
            at: "at",
            text: "text",
            who: "who",
            detail: "reason",
            tone: "tone",
            link: "link",
            filter: "filter",
            filters: [" Needs you ", "Boss"],
          },
        },
        { feed: FEED, view: { kind: "log", at: "at", text: "text", who: null, filters: null } },
      ],
    },
  },
  { name: "error-not-an-object", input: ["parts"] },
  { name: "error-no-parts", input: { title: "Empty", parts: [] } },
  { name: "error-parts-not-a-list", input: { parts: { feed: FEED } } },
  {
    name: "error-too-many-parts",
    input: { parts: Array.from({ length: 13 }, () => ({ feed: FEED, view: { kind: "text", text: "t" } })) },
  },
  { name: "error-part-not-an-object", input: { parts: ["stat"] } },
  { name: "error-feed-missing", input: { parts: [{ view: { kind: "text", text: "t" } }] } },
  { name: "error-feed-not-an-id", input: { parts: [{ feed: "hub-errors", view: { kind: "text", text: "t" } }] } },
  { name: "error-feed-braced", input: { parts: [{ feed: `{${FEED}}`, view: { kind: "text", text: "t" } }] } },
  { name: "error-view-missing", input: { parts: [{ feed: FEED }] } },
  { name: "error-view-unknown-kind", input: { parts: [{ feed: FEED, view: { kind: "gauge", value: "v" } }] } },
  { name: "error-stat-no-value", input: { parts: [{ feed: FEED, view: { kind: "stat", delta: "d" } }] } },
  { name: "error-stat-empty-value", input: { parts: [{ feed: FEED, view: { kind: "stat", value: "" } }] } },
  {
    name: "error-key-too-long",
    input: { parts: [{ feed: FEED, view: { kind: "text", text: "k".repeat(65) } }] },
  },
  { name: "error-key-with-a-space", input: { parts: [{ feed: FEED, view: { kind: "bars", label: "month name", value: "v" } }] } },
  { name: "error-optional-key-not-text", input: { parts: [{ feed: FEED, view: { kind: "stat", value: "v", tone: 3 } }] } },
  { name: "error-chart-unknown", input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "donut", x: "a", y: ["b"] } }] } },
  { name: "error-chart-no-x", input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "bar", y: ["b"] } }] } },
  { name: "error-chart-no-y", input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "bar", x: "a", y: [] } }] } },
  { name: "error-chart-y-not-keys", input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "bar", x: "a", y: ["b", 2] } }] } },
  {
    name: "error-chart-too-many-y",
    input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "line", x: "a", y: ["1", "2", "3", "4", "5", "6", "7", "8", "9"] } }] },
  },
  { name: "error-pie-two-columns", input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "pie", x: "a", y: ["b", "c"] } }] } },
  {
    name: "error-series-labels-short",
    input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "bar", x: "a", y: ["b", "c"], series_labels: ["B"] } }] },
  },
  {
    name: "error-series-labels-blank",
    input: { parts: [{ feed: FEED, view: { kind: "chart", chart: "bar", x: "a", y: ["b"], series_labels: [" "] } }] },
  },
  { name: "error-table-no-columns", input: { parts: [{ feed: FEED, view: { kind: "table", columns: [] } }] } },
  { name: "error-table-bad-column", input: { parts: [{ feed: FEED, view: { kind: "table", columns: ["a", { label: "B" }] } }] } },
  {
    name: "error-table-too-many-columns",
    input: { parts: [{ feed: FEED, view: { kind: "table", columns: Array.from({ length: 41 }, (_, i) => `c${i}`) } }] },
  },
  { name: "error-bars-no-label", input: { parts: [{ feed: FEED, view: { kind: "bars", value: "v" } }] } },
  { name: "error-flow-no-to", input: { parts: [{ feed: FEED, view: { kind: "flow", from: "a" } }] } },
  { name: "error-stages-no-state", input: { parts: [{ feed: FEED, view: { kind: "stages", name: "a" } }] } },
  { name: "error-agenda-no-start", input: { parts: [{ feed: FEED, view: { kind: "agenda", title: "title", end: "end" } }] } },
  { name: "error-agenda-colour-not-a-key", input: { parts: [{ feed: FEED, view: { kind: "agenda", start: "start", title: "title", colour: "slot 1" } }] } },
  { name: "error-timeline-no-lane", input: { parts: [{ feed: FEED, view: { kind: "timeline", from: "from", to: "to" } }] } },
  { name: "error-log-no-text", input: { parts: [{ feed: FEED, view: { kind: "log", at: "at" } }] } },
  { name: "error-log-filter-before-text", input: { parts: [{ feed: FEED, view: { kind: "log", at: "at", filter: "a b" } }] } },
  { name: "error-log-filters-without-filter", input: { parts: [{ feed: FEED, view: { kind: "log", at: "at", text: "text", filters: ["Boss"] } }] } },
  { name: "error-log-filter-without-filters", input: { parts: [{ feed: FEED, view: { kind: "log", at: "at", text: "text", filter: "filter" } }] } },
  {
    name: "error-log-filters-blank",
    input: { parts: [{ feed: FEED, view: { kind: "log", at: "at", text: "text", filter: "filter", filters: ["Boss", " "] } }] },
  },
  {
    name: "error-log-filters-not-a-list",
    input: { parts: [{ feed: FEED, view: { kind: "log", at: "at", text: "text", filter: "filter", filters: "Boss" } }] },
  },
  {
    name: "error-log-filters-repeated",
    input: { parts: [{ feed: FEED, view: { kind: "log", at: "at", text: "text", filter: "filter", filters: ["Boss", " Boss"] } }] },
  },
  {
    name: "error-log-too-many-filters",
    input: {
      parts: [{ feed: FEED, view: { kind: "log", at: "at", text: "text", filter: "filter", filters: ["a", "b", "c", "d", "e", "f", "g"] } }],
    },
  },
  { name: "error-custom-no-html", input: { parts: [{ feed: FEED, view: { kind: "custom", html: "  " } }] } },
  { name: "error-custom-only-a-bom", input: { parts: [{ feed: FEED, view: { kind: "custom", html: "\u{FEFF} " } }] } },
  {
    name: "error-custom-too-long",
    input: { parts: [{ feed: FEED, view: { kind: "custom", html: "x".repeat(65537) } }] },
  },
  {
    name: "error-second-part",
    input: { parts: [{ feed: FEED, view: { kind: "text", text: "t" } }, { feed: FEED, view: { kind: "chips" } }] },
  },
];

const APP_PARTS = [
  { feed: FEED, view: { kind: "stat", value: "count" } },
  { feed: FEED, view: { kind: "table", columns: ["date", "amount", "id"] } },
];
const anApp = (...actions: unknown[]) => ({ title: "Bank lines", parts: APP_PARTS, actions });
const EXPLAIN = { name: "explain", label: "Explain", tool: "freeagent.explain_transaction" };

export const APP_GOLDEN_CASES: { name: string; input: unknown }[] = [
  {
    name: "every-kind-of-action",
    input: anApp(
      { ...EXPLAIN, for: "picked", args: { id: "{row.id}", note: "Paid on {row.date}" }, undo: { tool: "freeagent.unexplain_transaction", args: { id: "{row.id}", was: "{result.explanation}" } } },
      { name: "one", label: "  Explain this one  ", tool: "freeagent.explain_transaction", for: "row", part: 2, args: { id: "{row.id}" } },
      { name: "refresh", label: "Look again", tool: "freeagent.sync", for: "none" },
      {
        name: "ask",
        label: "Add a note",
        tool: "freeagent.note",
        for: "form",
        form: { fields: [{ name: "note", label: "Note", type: "textarea", required: true }], submit_label: "Add" },
        args: { note: "{form.note}", plain: 4 },
        part: 1,
      },
    ),
  },
  {
    name: "defaults-filled",
    input: anApp({ name: "a", label: "A", tool: "x.y", for: null, args: null, undo: null }, { name: "b", label: "B", tool: "x.y", for: "row" }),
  },
  { name: "part-ignored-when-not-on-rows", input: anApp({ ...EXPLAIN, part: 9, form: "unused" }) },
  { name: "holes-left-alone-when-unknown", input: anApp({ ...EXPLAIN, args: { a: "{other.x}", b: "{row.id", c: "{ row.id }" } }) },
  { name: "twelve-actions", input: anApp(...Array.from({ length: 12 }, (_, i) => ({ ...EXPLAIN, name: `a${i}` }))) },
  { name: "error-widget-first", input: { parts: [], actions: [EXPLAIN] } },
  { name: "error-no-actions", input: { parts: APP_PARTS } },
  { name: "error-actions-empty", input: anApp() },
  { name: "error-too-many-actions", input: anApp(...Array.from({ length: 13 }, (_, i) => ({ ...EXPLAIN, name: `a${i}` }))) },
  { name: "error-action-not-an-object", input: anApp("explain") },
  { name: "error-name-missing", input: anApp({ label: "A", tool: "x.y" }) },
  { name: "error-name-with-a-dash", input: anApp({ ...EXPLAIN, name: "explain-it" }) },
  { name: "error-name-twice", input: anApp(EXPLAIN, { ...EXPLAIN, label: "Again" }) },
  { name: "error-label-blank", input: anApp({ ...EXPLAIN, label: "  " }) },
  { name: "error-tool-missing", input: anApp({ name: "a", label: "A" }) },
  { name: "error-tool-with-a-space", input: anApp({ ...EXPLAIN, tool: "freeagent explain" }) },
  { name: "error-tool-too-long", input: anApp({ ...EXPLAIN, tool: "t".repeat(129) }) },
  { name: "error-for-unknown", input: anApp({ ...EXPLAIN, for: "all" }) },
  { name: "error-rows-without-a-table", input: { parts: [APP_PARTS[0]], actions: [{ ...EXPLAIN, for: "picked" }] } },
  { name: "error-part-out-of-range", input: anApp({ ...EXPLAIN, for: "row", part: 3 }) },
  { name: "error-part-not-whole", input: anApp({ ...EXPLAIN, for: "row", part: 1.5 }) },
  { name: "error-part-as-text", input: anApp({ ...EXPLAIN, for: "row", part: "2" }) },
  { name: "error-part-not-a-table", input: anApp({ ...EXPLAIN, for: "picked", part: 1 }) },
  { name: "error-form-missing", input: anApp({ ...EXPLAIN, for: "form" }) },
  { name: "error-form-no-fields", input: anApp({ ...EXPLAIN, for: "form", form: { fields: [] } }) },
  {
    name: "error-form-too-many-fields",
    input: anApp({ ...EXPLAIN, for: "form", form: { fields: Array.from({ length: 65 }, (_, i) => ({ name: `f${i}`, type: "text" })) } }),
  },
  { name: "error-form-field-unnamed", input: anApp({ ...EXPLAIN, for: "form", form: { fields: [{ name: "a", type: "text" }, { type: "text" }] } }) },
  { name: "error-form-field-type", input: anApp({ ...EXPLAIN, for: "form", form: { fields: [{ name: "a", type: "colour" }] } }) },
  { name: "error-form-field-twice", input: anApp({ ...EXPLAIN, for: "form", form: { fields: [{ name: "a", type: "text" }, { name: "a", type: "email" }] } }) },
  { name: "error-args-a-list", input: anApp({ ...EXPLAIN, args: ["{row.id}"] }) },
  { name: "error-undo-no-tool", input: anApp({ ...EXPLAIN, undo: { args: {} } }) },
  { name: "error-undo-not-an-object", input: anApp({ ...EXPLAIN, undo: "freeagent.unexplain" }) },
  { name: "error-undo-args-text", input: anApp({ ...EXPLAIN, undo: { tool: "x.y", args: "id" } }) },
  { name: "error-row-hole-off-rows", input: anApp({ ...EXPLAIN, args: { id: ["{row.id}"] } }) },
  { name: "error-form-hole-unknown", input: anApp({ ...EXPLAIN, for: "form", form: { fields: [{ name: "a", type: "text" }] }, args: { b: "{form.b}" } }) },
  { name: "error-result-hole-outside-undo", input: anApp({ ...EXPLAIN, args: { id: "{result.id}" } }) },
  { name: "error-first-hole-by-text", input: anApp({ ...EXPLAIN, args: { z: "{row.z}", a: "{result.a} {row.b}" } }) },
  { name: "error-undo-hole", input: anApp({ ...EXPLAIN, undo: { tool: "x.y", args: { id: "{row.id}" } } }) },
  { name: "error-second-action", input: anApp(EXPLAIN, { name: "b", tool: "x.y" }) },
];
