// @vitest-environment jsdom

import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";

import { RichHostProvider } from "./host";
import styles from "./styles.css?raw";
import { WfWidget } from "./WfWidget";
import { validateWidget, type FeedFrame, type WidgetSpec } from "./widget";

beforeAll(() => {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    value: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
  });
  Object.defineProperty(window, "ResizeObserver", {
    writable: true,
    value: class {
      observe() {}
      disconnect() {}
    },
  });
});

afterEach(cleanup);

const MONEY = "6f1c2a9e-3b4d-4e5f-8a7b-1c2d3e4f5a6b";
const THEMES = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

const widget = (parts: unknown[]): WidgetSpec => {
  const validated = validateWidget({ parts });
  if (!validated.ok) throw new Error(validated.error);
  return validated.spec;
};

const money: FeedFrame = {
  columns: [
    { key: "label", label: "Label", type: "text" },
    { key: "gbp", label: "GBP", type: "number" },
    { key: "mood", label: "Mood", type: "text" },
    { key: "summary", label: "Summary", type: "text" },
  ],
  rows: [
    ["Business account", 24310, "good", "Most people are stuck in a **sign-in loop**."],
    ["Owed to you", 8400, "warn", ""],
  ],
};

describe("WfWidget", () => {
  it("draws each part from its feed's frame, titled, in its tone", () => {
    const spec = widget([
      { feed: MONEY, title: "Business account", view: { kind: "stat", value: "gbp", tone: "mood", unit: "£" } },
      { feed: MONEY, view: { kind: "bars", label: "label", value: "gbp" } },
      { feed: MONEY, view: { kind: "chips", label: "label", tone: "mood" } },
      { feed: MONEY, view: { kind: "text", text: "summary" } },
    ]);
    const { container } = render(<WfWidget spec={spec} frames={{ [MONEY]: money }} />);
    expect(screen.getByRole("region", { name: "Business account" })).not.toBeNull();
    expect(screen.getByText("£24,310").closest(".wf-stat")!.className).toContain("tone-good");
    expect(container.querySelectorAll(".wf-bar")).toHaveLength(2);
    expect((container.querySelectorAll(".wf-bar-fill")[1] as HTMLElement).style.width).toBe("35%");
    expect(screen.getByText("Owed to you", { selector: ".wf-chip" }).className).toContain("tone-warn");
    expect(screen.getByText("sign-in loop").tagName).toBe("STRONG");
  });

  it("says what a part is waiting for, what it lacks, and when its rows were cut", () => {
    const spec = widget([
      { feed: THEMES, view: { kind: "chips", label: "theme" } },
      { feed: MONEY, view: { kind: "bars", label: "month", value: "gbp" } },
      { feed: MONEY, view: { kind: "custom", html: "<b>hi</b>" } },
    ]);
    render(<WfWidget spec={spec} frames={{ [MONEY]: { ...money, cut: true } }} />);
    expect(screen.getByRole("status").textContent).toBe("Waiting for its data…");
    expect(screen.getByText("This widget needs the column ‘month’, which its feed no longer has.")).not.toBeNull();
    expect(screen.getByTitle("Made with custom code").getAttribute("sandbox")).toBe("allow-scripts");
    expect(screen.getAllByText("Showing the first 2,000 rows.")).toHaveLength(2);
  });

  it("never fetches a remote image a feed's text names, even where the host draws them", () => {
    const spec = widget([{ feed: MONEY, view: { kind: "text", text: "summary" } }]);
    const frame: FeedFrame = { ...money, rows: [["", 0, "", "Look ![a pixel](https://example.com/pixel.png)"]] };
    const { container } = render(
      <RichHostProvider host={{ remoteImages: "render" }}>
        <WfWidget spec={spec} frames={{ [MONEY]: frame }} />
      </RichHostProvider>,
    );
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("a.wf-remote-image")?.getAttribute("href")).toBe("https://example.com/pixel.png");
  });

  it("draws a chart part with the chart block", async () => {
    const spec = widget([{ feed: MONEY, view: { kind: "chart", chart: "pie", x: "label", y: ["gbp"] } }]);
    const { container } = render(<WfWidget spec={spec} frames={{ [MONEY]: money }} />);
    await waitFor(() => expect(container.querySelector(".wf-chart")).not.toBeNull(), { timeout: 5000 });
  });

  it("lets an app pick a table part's rows and act on one", async () => {
    const spec = widget([
      { feed: MONEY, view: { kind: "stat", value: "gbp" } },
      { feed: MONEY, view: { kind: "table", columns: ["label", "gbp"] } },
    ]);
    const picks: ReadonlySet<number>[] = [];
    const acted: [string, number][] = [];
    const draw = (picked: ReadonlySet<number>) => (
      <WfWidget
        spec={spec}
        frames={{ [MONEY]: money }}
        picks={{
          1: {
            picked,
            onPick: (next) => picks.push(next),
            rowActions: [{ name: "explain", label: "Explain" }],
            onRow: (action, row) => acted.push([action, row]),
          },
        }}
      />
    );
    const { rerender } = render(draw(new Set()));
    const second = await screen.findByLabelText("Pick row 2");
    fireEvent.click(second);
    expect([...picks[0]]).toEqual([1]);
    rerender(draw(new Set([1])));
    expect((screen.getByLabelText("Pick every row") as HTMLInputElement).indeterminate).toBe(true);
    expect(screen.getByLabelText("Pick row 2").closest("tr")!.className).toBe("wf-picked");
    fireEvent.click(screen.getByLabelText("Pick every row"));
    expect([...picks[1]]).toEqual([0, 1]);
    fireEvent.click(screen.getAllByRole("button", { name: "Explain" })[0]);
    expect(acted).toEqual([["explain", 0]]);
    expect(screen.getByText("24,310", { selector: "td" })).not.toBeNull();
  });

  it("paints tones from the theme's status tokens alone", () => {
    for (const [tone, token] of [
      ["good", "--rich-good"],
      ["warn", "--rich-warn"],
      ["bad", "--rich-bad"],
      ["accent", "--rich-accent"],
      ["default", "--rich-muted"],
    ]) {
      expect(styles).toContain(`.wf-widget .tone-${tone} { --wf-tone: var(${token}); }`);
    }
    const widgetRules = styles.slice(styles.indexOf("/* Library widgets"));
    expect(widgetRules).not.toMatch(/#[0-9a-f]{3,8}\b/i);
  });

  it("draws an agenda by day, each dot its calendar's colour, and moves on each minute", () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    try {
      vi.setSystemTime(new Date("2026-12-24T10:58:00Z"));
      const spec = widget([{ feed: MONEY, view: { kind: "agenda", start: "start", end: "end", title: "title", label: "calendar", colour: "colour" } }]);
      const day: FeedFrame = {
        columns: [
          { key: "start", label: "Start", type: "date" },
          { key: "end", label: "End", type: "date" },
          { key: "title", label: "Title", type: "text" },
          { key: "calendar", label: "Calendar", type: "text" },
          { key: "colour", label: "Colour", type: "number" },
        ],
        rows: [
          ["2026-12-24T11:00:00Z", "2026-12-24T12:00:00Z", "Dentist", "Home", 2],
          ["2026-12-24T14:00:00Z", "2026-12-24T15:00:00Z", "Retro", "Work", 12],
        ],
      };
      const { container } = render(<WfWidget spec={spec} frames={{ [MONEY]: day }} />);
      expect(screen.getByRole("region", { name: "Today" })).not.toBeNull();
      expect(screen.getByText(/^Next: Dentist at \d\d:00, in 2 minutes\.$/)).not.toBeNull();
      expect(container.querySelector(".wf-agenda-dot.series-2")).not.toBeNull();
      expect(container.querySelectorAll(".wf-agenda-dot:not([class*=series])")).toHaveLength(1);
      act(() => void vi.advanceTimersByTime(60_000));
      expect(screen.getByText(/^Next: Dentist at \d\d:00, in 1 minute\.$/)).not.toBeNull();
      act(() => void vi.advanceTimersByTime(2 * 60_000));
      expect(screen.getByText(/^Next: Retro at \d\d:00\.$/)).not.toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("styles every agenda colour slot from the theme", () => {
    for (let n = 1; n <= 8; n++) expect(styles).toContain(`.wf-agenda-dot.series-${n} { --wf-dot: var(--rich-series-${n}); }`);
  });
  it("opens a timeline's lane through its host, and moves its now line on each minute", () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    try {
      vi.setSystemTime(new Date("2026-12-24T12:00:00Z"));
      const spec = widget([{ feed: MONEY, view: { kind: "timeline", lane: "lane", from: "from", to: "to", label: "who", state: "state", tone: "tone", link: "link" } }]);
      const lanes: FeedFrame = {
        columns: ["lane", "who", "state", "tone", "from", "to", "link"].map((key) => ({ key, label: key, type: key === "from" || key === "to" ? "date" : "text" })),
        rows: [
          ["session:s1", "Fix the login", "Working", "accent", "2026-12-24T11:00:00Z", null, "desk://session/s1"],
          ["agent:atlas", "Atlas", "Done", "good", "2026-12-24T10:00:00Z", "2026-12-24T10:30:00Z", null],
        ],
      };
      const open = vi.fn();
      const { container, rerender } = render(<WfWidget spec={spec} frames={{ [MONEY]: lanes }} open={open} />);
      fireEvent.click(screen.getByRole("button", { name: "Fix the login" }));
      expect(open).toHaveBeenCalledWith("desk://session/s1");
      expect(screen.queryByRole("button", { name: "Atlas" })).toBeNull();
      expect(screen.getByRole("img", { name: /^Working \d\d:00–now$/ }).className).toContain("tone-accent");
      expect(container.querySelectorAll(".wf-timeline-key")).toHaveLength(2);
      const label = () => container.querySelector(".wf-timeline-now-label")!.textContent;
      const before = label();
      act(() => void vi.advanceTimersByTime(60_000));
      expect(label()).not.toBe(before);
      rerender(<WfWidget spec={spec} frames={{ [MONEY]: lanes }} />);
      expect(screen.queryByRole("button", { name: "Fix the login" })).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("filters a log in place and opens an entry through its host", () => {
    const spec = widget([
      {
        feed: MONEY,
        view: { kind: "log", at: "at", text: "text", who: "who", detail: "reason", tone: "tone", link: "link", filter: "filter", filters: ["Needs you", "Boss"] },
      },
    ]);
    const now = Date.now();
    const log: FeedFrame = {
      columns: ["at", "who", "text", "reason", "tone", "filter", "link"].map((key) => ({ key, label: key, type: key === "at" ? "date" : "text" })),
      rows: [
        [new Date(now - 60_000).toISOString(), "Atlas", "asked to deploy", null, "warn", "Needs you", "desk://agent/atlas"],
        [new Date(now - 120_000).toISOString(), "Desk", "allowed a read", "It only reads.", "accent", "Boss", null],
      ],
    };
    const open = vi.fn();
    const { container, rerender } = render(<WfWidget spec={spec} frames={{ [MONEY]: log }} open={open} />);
    const filters = within(screen.getByRole("group", { name: "Show" }));
    expect(filters.getAllByRole("button").map((r) => [r.textContent, r.getAttribute("aria-pressed")])).toEqual([
      ["All", "true"],
      ["Needs you", "false"],
      ["Boss", "false"],
    ]);
    expect(container.querySelectorAll(".wf-log-entry")).toHaveLength(2);
    expect(screen.getByText("It only reads.")).not.toBeNull();
    fireEvent.click(filters.getByRole("button", { name: "Boss" }));
    expect(container.querySelectorAll(".wf-log-entry")).toHaveLength(1);
    expect(screen.queryByText("asked to deploy")).toBeNull();
    fireEvent.click(filters.getByRole("button", { name: "Needs you" }));
    fireEvent.click(screen.getByRole("button", { name: /asked to deploy/ }));
    expect(open).toHaveBeenCalledWith("desk://agent/atlas");
    expect(container.querySelector(".wf-log-entry")!.className).toContain("tone-warn");
    const fewer = widget([{ feed: MONEY, view: { ...spec.parts[0]!.view, filters: ["Boss"] } as never }]);
    rerender(<WfWidget spec={fewer} frames={{ [MONEY]: log }} open={open} />);
    expect(filters.getAllByRole("button").map((r) => [r.textContent, r.getAttribute("aria-pressed")])).toEqual([
      ["All", "true"],
      ["Boss", "false"],
    ]);
    expect(container.querySelectorAll(".wf-log-entry")).toHaveLength(2);
  });

  it("keeps a timeline's rows and a log's entries at fixed heights, coloured from the theme", () => {
    for (const rule of [".wf-timeline-row { height: 18px; }", "height: 44px;", ".wf-log-filters { display: flex; gap: 2px; height: 26px;"]) expect(styles).toContain(rule);
  });
});
