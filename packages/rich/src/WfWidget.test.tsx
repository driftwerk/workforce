// @vitest-environment jsdom

import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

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
});
