import { describe, expect, it } from "vitest";

import { MAX_NODES } from "./spec";
import type { FeedFrame, WidgetView } from "./widget";
import { MAX_LIST, showPart } from "./widgetViews";

const frame = (columns: [string, FeedFrame["columns"][number]["type"]][], rows: FeedFrame["rows"]): FeedFrame => ({
  columns: columns.map(([key, type]) => ({ key, label: key[0].toUpperCase() + key.slice(1), type })),
  rows,
});

const money = frame(
  [
    ["month", "text"],
    ["in", "number"],
    ["out", "number"],
  ],
  [
    ["Jul", 900, 700],
    ["Aug", 1050, null],
  ],
);

describe("a widget part", () => {
  it("waits while its feed has no data, and custom code isn't drawn yet", () => {
    expect(showPart({ kind: "text", text: "summary" }, undefined)).toEqual({ kind: "waiting" });
    expect(showPart({ kind: "custom", html: "<p/>" }, money)).toEqual({ kind: "custom", html: "<p/>" });
  });

  it("names the column its feed no longer gives", () => {
    expect(showPart({ kind: "bars", label: "month", value: "count" }, money)).toEqual({ kind: "missing", column: "count" });
  });

  it("says when its feed has no rows", () => {
    expect(showPart({ kind: "text", text: "month" }, { ...money, rows: [] })).toEqual({ kind: "empty" });
  });
});

describe("a stat", () => {
  const balance = frame(
    [
      ["gbp", "number"],
      ["change", "number"],
      ["mood", "text"],
      ["note", "text"],
    ],
    [[24310, 3120, "good", "2 invoices overdue"]],
  );

  it("shows the first row's value with its unit, a signed change and its tone", () => {
    const view: WidgetView = { kind: "stat", value: "gbp", delta: "change", tone: "mood", unit: "£" };
    expect(showPart(view, balance)).toEqual({ kind: "stat", stat: { value: "£24,310", delta: "+£3,120", tone: "good" } });
  });

  it("shows a change in words as it is, and an unknown tone as the default", () => {
    const view: WidgetView = { kind: "stat", value: "gbp", delta: "note", tone: "note" };
    expect(showPart(view, balance)).toEqual({
      kind: "stat",
      stat: { value: "24,310", delta: "2 invoices overdue", tone: "default" },
    });
  });
});

describe("a chart", () => {
  it("plots each y column against x, with its series labels, gaps as zero", () => {
    const view: WidgetView = { kind: "chart", chart: "bar", x: "month", y: ["in", "out"], series_labels: ["Money in", "Money out"], stacked: false, horizontal: false };
    const shown = showPart(view, money);
    expect(shown.kind).toBe("chart");
    if (shown.kind !== "chart") return;
    expect(shown.spec.labels).toEqual(["Jul", "Aug"]);
    expect(shown.spec.series).toEqual([
      { name: "Money in", data: [900, 1050] },
      { name: "Money out", data: [700, 0] },
    ]);
    expect(shown.spec.x_label).toBe("Month");
  });

  it("names a series after its column without labels, and pairs a scatter's points", () => {
    const view: WidgetView = { kind: "chart", chart: "scatter", x: "in", y: ["out"], stacked: false, horizontal: false };
    const shown = showPart(view, money);
    if (shown.kind !== "chart") throw new Error(shown.kind);
    expect(shown.spec.series).toEqual([{ name: "Out", data: [[900, 700]] }]);
  });

  it("can't draw a scatter with no numeric points, and says why", () => {
    const view: WidgetView = { kind: "chart", chart: "scatter", x: "month", y: ["in"], stacked: false, horizontal: false };
    expect(showPart(view, money)).toEqual({ kind: "broken", error: "series 1 has no data" });
  });
});

describe("a table", () => {
  it("takes the columns it names, labelled from the view or the feed, numbers right-aligned", () => {
    const view: WidgetView = { kind: "table", columns: [{ key: "out", label: "Spent", format: "currency", unit: "£" }, { key: "month" }] };
    expect(showPart(view, money)).toEqual({
      kind: "table",
      spec: {
        mode: "inline",
        columns: [
          { key: "out", label: "Spent", align: "right", format: "currency", unit: "£" },
          { key: "month", label: "Month" },
        ],
        rows: [
          [700, "Jul"],
          [null, "Aug"],
        ],
      },
    });
  });
});

describe("bars and chips", () => {
  const work = frame(
    [
      ["kind", "text"],
      ["n", "number"],
      ["cap", "number"],
      ["tone", "text"],
    ],
    [
      ["Coding", 9, 10, "accent"],
      ["Reviews", 4, null, "warn"],
      [null, 2, 10, "bad"],
    ],
  );

  it("draws a bar per row against its own max, else the largest", () => {
    const shown = showPart({ kind: "bars", label: "kind", value: "n", max: "cap" }, work);
    expect(shown).toEqual({
      kind: "bars",
      bars: [
        { label: "Coding", value: "9", share: 0.9 },
        { label: "Reviews", value: "4", share: 4 / 9 },
        { label: "–", value: "2", share: 0.2 },
      ],
    });
  });

  it("shows only the first rows of a long list, and says so", () => {
    const long = { ...work, rows: Array.from({ length: MAX_LIST + 5 }, (_, i) => [`k${i}`, i, null, null]) };
    const shown = showPart({ kind: "bars", label: "kind", value: "n" }, long);
    if (shown.kind !== "bars") throw new Error(shown.kind);
    expect(shown.bars).toHaveLength(MAX_LIST);
    expect(shown.note).toBe(`Showing the first ${MAX_LIST} rows.`);
  });

  it("draws a chip per labelled row in its tone", () => {
    expect(showPart({ kind: "chips", label: "kind", tone: "tone" }, work)).toEqual({
      kind: "chips",
      chips: [
        { label: "Coding", tone: "accent" },
        { label: "Reviews", tone: "warn" },
      ],
    });
  });
});

describe("stages and flows", () => {
  it("lays a pipeline's stages left to right in order, toned by their state", () => {
    const ci = frame(
      [
        ["step", "text"],
        ["state", "text"],
        ["at", "number"],
      ],
      [
        ["Build", "running", 2],
        ["Checks", "passed", 1],
        ["Deploy", "Failed", 3],
        ["Live", "waiting", 4],
      ],
    );
    const shown = showPart({ kind: "stages", name: "step", state: "state", order: "at" }, ci);
    if (shown.kind !== "diagram") throw new Error(shown.kind);
    expect(shown.spec.direction).toBe("right");
    expect(shown.spec.nodes.map((n) => [n.label, n.tone])).toEqual([
      ["Checks (passed)", "good"],
      ["Build (running)", "accent"],
      ["Deploy (Failed)", "bad"],
      ["Live (waiting)", "default"],
    ]);
    expect(shown.spec.edges.map((e) => [e.from, e.to])).toEqual([
      ["s0", "s1"],
      ["s1", "s2"],
      ["s2", "s3"],
    ]);
  });

  it("draws one edge per row between named nodes, toning the node it points at", () => {
    const moves = frame(
      [
        ["from", "text"],
        ["to", "text"],
        ["n", "number"],
        ["tone", "text"],
      ],
      [
        ["Triage", "Doing", 3, "accent"],
        ["Doing", "Done", 2, "good"],
        ["Doing", "Doing", null, null],
        [null, "Done", 1, null],
      ],
    );
    const shown = showPart({ kind: "flow", from: "from", to: "to", label: "n", tone: "tone" }, moves);
    if (shown.kind !== "diagram") throw new Error(shown.kind);
    expect(shown.spec.nodes.map((n) => [n.id, n.label, n.tone])).toEqual([
      ["n0", "Triage", "default"],
      ["n1", "Doing", "default"],
      ["n2", "Done", "good"],
    ]);
    expect(shown.spec.edges.map((e) => [e.from, e.to, e.label])).toEqual([
      ["n0", "n1", "3"],
      ["n1", "n2", "2"],
      ["n1", "n1", undefined],
    ]);
    expect(shown.note).toBeUndefined();
  });

  it("stops at the diagram's limits and says how much it shows", () => {
    const chain = frame(
      [
        ["from", "text"],
        ["to", "text"],
      ],
      Array.from({ length: MAX_NODES + 3 }, (_, i) => [`n${i}`, `n${i + 1}`]),
    );
    const shown = showPart({ kind: "flow", from: "from", to: "to" }, chain);
    if (shown.kind !== "diagram") throw new Error(shown.kind);
    expect(shown.spec.nodes).toHaveLength(MAX_NODES);
    expect(shown.note).toBe(`Showing the first ${MAX_NODES - 1} links.`);
  });
});

describe("an agenda", () => {
  const view: WidgetView = { kind: "agenda", start: "start", end: "end", title: "title", all_day: "all_day", label: "calendar", colour: "colour" };
  const columns: [string, FeedFrame["columns"][number]["type"]][] = [
    ["start", "date"],
    ["end", "date"],
    ["all_day", "bool"],
    ["title", "text"],
    ["calendar", "text"],
    ["colour", "number"],
  ];
  const at = { now: Date.parse("2026-12-24T10:35:00Z"), zone: "Europe/London" };
  const events = frame(columns, [
    ["2026-12-24T11:00:00Z", "2026-12-24T12:00:00Z", false, "Dentist", "Home", 2],
    ["2026-12-24T11:30:00Z", "2026-12-24T12:30:00Z", false, "Design review", "Work", 1],
    ["2026-12-24T00:00:00Z", "2026-12-25T00:00:00Z", true, "Christmas Eve", "UK holidays", 4],
    ["2026-12-24T09:00:00Z", "2026-12-24T09:15:00Z", false, "Standup", "Work", 1],
    ["2026-12-23T22:00:00Z", "2026-12-24T11:00:00Z", false, "Night shift", "Work", 9],
    ["2026-12-25T00:00:00Z", "2026-12-27T00:00:00Z", true, "Christmas", "UK holidays", 4],
    ["2026-12-26T14:00:00Z", null, false, "Call", null, null],
  ]);

  it("groups events by day in the viewer's zone, all-day first, an ongoing one under today, ended ones faded", () => {
    const shown = showPart(view, events, at);
    if (shown.kind !== "agenda") throw new Error(shown.kind);
    expect(shown.days).toEqual([
      {
        day: "2026-12-24",
        name: "Today",
        rows: [
          { time: "All day", title: "Christmas Eve", label: "UK holidays", colour: 4, past: false },
          { time: "22:00–11:00", title: "Night shift", label: "Work", colour: null, past: false },
          { time: "09:00–09:15", title: "Standup", label: "Work", colour: 1, past: true },
          { time: "11:00–12:00", title: "Dentist", label: "Home", colour: 2, past: false },
          { time: "11:30–12:30", title: "Design review", label: "Work", colour: 1, past: false },
        ],
      },
      { day: "2026-12-25", name: "Tomorrow", rows: [{ time: "All day", title: "Christmas", label: "UK holidays", colour: 4, past: false }] },
      { day: "2026-12-26", name: "Sat 26 Dec", rows: [{ time: "14:00", title: "Call", colour: null, past: false }] },
    ]);
    expect(shown.next).toBe("Next: Dentist at 11:00, in 25 minutes. It overlaps Design review by 30 minutes.");
  });

  it("gives times in the viewer's zone", () => {
    const shown = showPart(view, events, { ...at, zone: "America/New_York" });
    if (shown.kind !== "agenda") throw new Error(shown.kind);
    expect(shown.days[0].rows.find((r) => r.title === "Dentist")?.time).toBe("06:00–07:00");
    expect(shown.days[0].rows[0]).toMatchObject({ time: "All day", title: "Christmas Eve" });
  });

  it("says the next event's day when it isn't today, and no wait when it's over an hour off", () => {
    const later = showPart(view, events, { ...at, now: Date.parse("2026-12-24T13:00:00Z") });
    expect(later).toMatchObject({ next: "Next: Call on Sat 26 Dec at 14:00." });
    const soon = showPart(view, events, { ...at, now: Date.parse("2026-12-24T09:30:00Z") });
    expect(soon).toMatchObject({ next: "Next: Dentist at 11:00. It overlaps Design review by 30 minutes." });
    const tomorrow = frame(columns, [["2026-12-25T09:00:00Z", "2026-12-25T09:30:00Z", false, "Walk", "Home", 3]]);
    expect(showPart(view, tomorrow, at)).toMatchObject({ next: "Next: Walk tomorrow at 09:00." });
  });

  it("reads seconds and milliseconds as the hub does, and leaves out rows without a start or title", () => {
    const loose = frame(columns, [
      [Date.parse("2026-12-24T15:00:00Z") / 1000, null, null, "From seconds", null, null],
      [Date.parse("2026-12-24T16:00:00Z"), null, null, "From milliseconds", null, null],
      [null, null, null, "No start", null, null],
      ["2026-12-24T17:00:00Z", null, null, null, null, null],
    ]);
    const shown = showPart(view, loose, at);
    if (shown.kind !== "agenda") throw new Error(shown.kind);
    expect(shown.days[0].rows.map((r) => [r.time, r.title])).toEqual([
      ["15:00", "From seconds"],
      ["16:00", "From milliseconds"],
    ]);
    expect(showPart(view, frame(columns, [[null, null, null, "No start", null, null]]), at)).toEqual({ kind: "empty" });
  });

  it("draws with only its start and title", () => {
    const bare = frame(
      [
        ["when", "date"],
        ["what", "text"],
      ],
      [["2026-12-24T12:00:00Z", "Lunch"]],
    );
    expect(showPart({ kind: "agenda", start: "when", title: "what" }, bare, at)).toEqual({
      kind: "agenda",
      days: [{ day: "2026-12-24", name: "Today", rows: [{ time: "12:00", title: "Lunch", colour: null, past: false }] }],
      next: "Next: Lunch at 12:00.",
    });
  });

  it(`shows the first ${MAX_LIST} events`, () => {
    const many = frame(
      columns,
      Array.from({ length: MAX_LIST + 3 }, (_, i) => [new Date(Date.parse("2026-12-24T12:00:00Z") + i * 60_000).toISOString(), null, false, `E${i}`, null, null]),
    );
    const shown = showPart(view, many, at);
    if (shown.kind !== "agenda") throw new Error(shown.kind);
    expect(shown.days[0].rows).toHaveLength(MAX_LIST);
    expect(shown.note).toBe(`Showing the first ${MAX_LIST} events.`);
  });
});

describe("a timeline", () => {
  const view: WidgetView = { kind: "timeline", lane: "lane", from: "from", to: "to", label: "who", state: "state", tone: "tone", link: "link" };
  const columns: [string, FeedFrame["columns"][number]["type"]][] = [
    ["lane", "text"],
    ["who", "text"],
    ["state", "text"],
    ["tone", "text"],
    ["from", "date"],
    ["to", "date"],
    ["link", "text"],
  ];
  const at = { now: Date.parse("2026-12-24T14:30:00Z"), zone: "Europe/London" };
  const spans = frame(columns, [
    ["agent:atlas", "Atlas", "Done", "good", "2026-12-24T09:10:00Z", "2026-12-24T10:00:00Z", "desk://agent/atlas"],
    ["session:s1", "Fix the login", "Working", "accent", "2026-12-24T13:00:00Z", null, "desk://session/s1"],
    ["agent:atlas", "Atlas", "Waiting on you", "warn", "2026-12-24T11:00:00Z", "2026-12-24T12:00:00Z", "desk://agent/atlas"],
    ["agent:old", "Yesterday's", "Done", "good", "2026-12-23T20:00:00Z", "2026-12-23T21:00:00Z", "javascript:alert(1)"],
    ["agent:late", "Late", "Done", "good", "2026-12-23T23:00:00Z", "2026-12-24T08:00:00Z", "javascript:alert(1)"],
  ]);

  it("draws today from its first stretch's hour to now, running lanes first, then the latest", () => {
    const shown = showPart(view, spans, at);
    if (shown.kind !== "timeline") throw new Error(shown.kind);
    expect(shown.lanes.map((l) => [l.key, l.label, l.link])).toEqual([
      ["session:s1", "Fix the login", "desk://session/s1"],
      ["agent:atlas", "Atlas", "desk://agent/atlas"],
      ["agent:late", "Late", undefined],
    ]);
    expect(shown.now).toBe("14:30");
    expect(shown.ticks.map((t) => t.time)).toEqual(["00:00", "02:00", "04:00", "06:00", "08:00", "10:00", "12:00", "14:00"]);
    expect(shown.ticks[1].left).toBeCloseTo((2 / 14.5) * 100);
    expect(shown.lanes[1].spans.map((s) => [s.said, s.tone])).toEqual([
      ["Done 09:10–10:00", "good"],
      ["Waiting on you 11:00–12:00", "warn"],
    ]);
    expect(shown.lanes[0].spans[0]).toMatchObject({ said: "Working 13:00–now", left: (13 / 14.5) * 100, width: (1.5 / 14.5) * 100 });
    expect(shown.lanes[2].spans[0]).toMatchObject({ said: "Done 00:00–08:00", left: 0 });
    expect(shown.legend).toEqual([
      { state: "Working", tone: "accent" },
      { state: "Done", tone: "good" },
      { state: "Waiting on you", tone: "warn" },
    ]);
  });

  it("keeps to the viewer's own midnight", () => {
    const shown = showPart(view, spans, { ...at, zone: "America/New_York" });
    if (shown.kind !== "timeline") throw new Error(shown.kind);
    expect(shown.lanes.map((l) => l.key)).toEqual(["session:s1", "agent:atlas", "agent:late"]);
    expect(shown.lanes[2].spans[0].said).toBe("Done 00:00–03:00");
    expect(shown.now).toBe("09:30");
  });

  it("finds midnight on the day the clocks go forward", () => {
    const spring = { now: Date.parse("2026-03-29T12:00:00Z"), zone: "Europe/London" };
    const shown = showPart(view, frame(columns, [["agent:atlas", "Atlas", "Done", "good", "2026-03-28T23:00:00Z", "2026-03-29T02:00:00Z", null]]), spring);
    if (shown.kind !== "timeline") throw new Error(shown.kind);
    expect(shown.lanes[0].spans[0]).toMatchObject({ said: "Done 00:00–03:00", left: 0 });
    expect(shown.ticks.map((t) => t.time)).toEqual(["00:00", "02:00", "04:00", "06:00", "08:00", "10:00", "12:00"]);
  });

  it("draws a stretch begun just now wide enough to see, and names a lane by its key alone", () => {
    const bare: WidgetView = { kind: "timeline", lane: "lane", from: "from" };
    const shown = showPart(bare, frame(columns, [["agent:atlas", null, null, null, "2026-12-24T14:29:50Z", null, null]]), at);
    if (shown.kind !== "timeline") throw new Error(shown.kind);
    expect(shown.lanes).toEqual([{ key: "agent:atlas", label: "agent:atlas", spans: [expect.objectContaining({ tone: "default", said: "14:29–now" })] }]);
    expect(shown.lanes[0].spans[0].width).toBeGreaterThanOrEqual(0.6);
    expect(shown.legend).toEqual([]);
  });

  it("has nothing to draw when nothing happened today", () => {
    expect(showPart(view, frame(columns, [spans.rows[3]]), at)).toEqual({ kind: "empty" });
  });

  it(`shows the first ${MAX_LIST} lanes`, () => {
    const many = frame(
      columns,
      Array.from({ length: MAX_LIST + 2 }, (_, i) => [`agent:a${i}`, `A${i}`, null, null, "2026-12-24T12:00:00Z", "2026-12-24T13:00:00Z", null]),
    );
    const shown = showPart(view, many, at);
    if (shown.kind !== "timeline") throw new Error(shown.kind);
    expect(shown.lanes).toHaveLength(MAX_LIST);
    expect(shown.note).toBe(`Showing the first ${MAX_LIST} lanes.`);
  });
});

describe("a log", () => {
  const view: WidgetView = {
    kind: "log",
    at: "at",
    text: "text",
    who: "who",
    detail: "reason",
    tone: "tone",
    link: "link",
    filter: "filter",
    filters: ["Needs you", "Boss"],
  };
  const columns: [string, FeedFrame["columns"][number]["type"]][] = [
    ["at", "date"],
    ["who", "text"],
    ["text", "text"],
    ["reason", "text"],
    ["tone", "text"],
    ["filter", "text"],
    ["link", "text"],
  ];
  const at = { now: Date.parse("2026-12-24T14:30:00Z"), zone: "Europe/London" };
  const entries = frame(columns, [
    ["2026-12-24T09:00:00Z", "Atlas", "asked to run the migration", null, "warn", "Needs you", "desk://agent/atlas"],
    ["2026-12-24T13:15:00Z", "Desk", "allowed it", "It only reads.", "accent", "Boss", null],
    ["2026-12-23T18:05:00Z", "Fix the login", "finished", null, "good", null, "desk://session/s1"],
    ["2026-12-21T08:00:00Z", null, "Summary of the week", null, null, null, "ftp://x"],
    [null, "Nobody", "never happened", null, null, null, null],
  ]);

  it("lists entries newest first under each day's name", () => {
    const shown = showPart(view, entries, at);
    if (shown.kind !== "log") throw new Error(shown.kind);
    expect(shown.filters).toEqual(["Needs you", "Boss"]);
    expect(shown.days).toEqual([
      {
        day: "2026-12-24",
        name: "Today",
        entries: [
          { time: "13:15", who: "Desk", text: "allowed it", detail: "It only reads.", tone: "accent" },
          { time: "09:00", who: "Atlas", text: "asked to run the migration", tone: "warn", link: "desk://agent/atlas" },
        ],
      },
      { day: "2026-12-23", name: "Yesterday", entries: [{ time: "18:05", who: "Fix the login", text: "finished", tone: "good", link: "desk://session/s1" }] },
      { day: "2026-12-21", name: "Mon 21 Dec", entries: [{ time: "08:00", text: "Summary of the week", tone: "default" }] },
    ]);
  });

  it("shows only what's under the filter picked, and everything for one it doesn't offer", () => {
    const boss = showPart(view, entries, at, "Boss");
    if (boss.kind !== "log") throw new Error(boss.kind);
    expect(boss.days.flatMap((d) => d.entries.map((e) => e.text))).toEqual(["allowed it"]);
    const none = showPart(view, frame(columns, [entries.rows[2]]), at, "Needs you");
    expect(none).toEqual({ kind: "log", days: [], filters: ["Needs you", "Boss"] });
    const unknown = showPart(view, entries, at, "Nobody's");
    if (unknown.kind !== "log") throw new Error(unknown.kind);
    expect(unknown.days.flatMap((d) => d.entries)).toHaveLength(4);
  });

  it("draws with only its time and text, offering no filters", () => {
    const shown = showPart({ kind: "log", at: "at", text: "text" }, entries, { ...at, zone: "America/New_York" });
    if (shown.kind !== "log") throw new Error(shown.kind);
    expect(shown.filters).toBeUndefined();
    expect(shown.days[0]).toEqual({
      day: "2026-12-24",
      name: "Today",
      entries: [
        { time: "08:15", text: "allowed it", tone: "default" },
        { time: "04:00", text: "asked to run the migration", tone: "default" },
      ],
    });
  });

  it(`shows the first ${MAX_LIST} entries`, () => {
    const many = frame(
      columns,
      Array.from({ length: MAX_LIST + 1 }, (_, i) => [new Date(Date.parse("2026-12-24T12:00:00Z") + i * 60_000).toISOString(), null, `E${i}`, null, null, null, null]),
    );
    const shown = showPart(view, many, at);
    if (shown.kind !== "log") throw new Error(shown.kind);
    expect(shown.days[0].entries).toHaveLength(MAX_LIST);
    expect(shown.days[0].entries[0].text).toBe(`E${MAX_LIST}`);
    expect(shown.note).toBe(`Showing the first ${MAX_LIST} entries.`);
  });
});
