// @vitest-environment jsdom

import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { RichHostProvider } from "./host";
import { CUSTOM_POLICY, customDocument, WfCustom } from "./WfCustom";
import type { FeedFrame } from "./widget";

beforeAll(() => {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    value: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
  });
});

afterEach(cleanup);

const FEED = "6f1c2a9e-3b4d-4e5f-8a7b-1c2d3e4f5a6b";
const frame: FeedFrame = { columns: [{ key: "n", label: "N", type: "number" }], rows: [[3]] };

const drawn = () => screen.getByTitle("Made with custom code") as HTMLIFrameElement;

const tell = (data: unknown, source: MessageEventSource | null) =>
  act(() => {
    window.dispatchEvent(new MessageEvent("message", { data, source }));
  });

describe("WfCustom", () => {
  it("draws the agent's code in a frame with scripts but no origin, network or host", () => {
    render(<WfCustom html="<p id=x>hi</p>" frames={{ [FEED]: frame }} />);
    const iframe = drawn();
    expect(iframe.getAttribute("sandbox")).toBe("allow-scripts");
    expect(iframe.getAttribute("referrerpolicy")).toBe("no-referrer");
    const doc = iframe.getAttribute("srcdoc")!;
    expect(doc).toContain(`content="${CUSTOM_POLICY}"`);
    expect(doc.indexOf("Content-Security-Policy")).toBeLessThan(doc.indexOf("<p id=x>hi</p>"));
    expect(CUSTOM_POLICY).toContain("default-src 'none'");
    expect(CUSTOM_POLICY).not.toMatch(/connect-src|allow-same-origin|https?:/);
    expect(customDocument("<b>x</b>")).toMatch(/<body><b>x<\/b><\/body><\/html>$/);
  });

  it("sends its frames and theme once drawn, and takes only a height from its own frame", () => {
    render(
      <div style={{ ["--rich-accent" as string]: "rgb(4, 5, 6)" }}>
        <WfCustom html="<p>hi</p>" frames={{ [FEED]: frame }} />
      </div>,
    );
    const iframe = drawn();
    const post = vi.spyOn(iframe.contentWindow!, "postMessage");
    tell({ ready: "drawn" }, window);
    expect(post).not.toHaveBeenCalled();
    tell({ ready: "drawn" }, iframe.contentWindow);
    expect(post).toHaveBeenCalledWith(
      { frames: { [FEED]: frame }, theme: expect.objectContaining({ "--rich-accent": "rgb(4, 5, 6)" }) },
      "*",
    );

    tell({ height: 320 }, window);
    expect(iframe.style.height).toBe("160px");
    tell({ height: "tall" }, iframe.contentWindow);
    expect(iframe.style.height).toBe("160px");
    tell({ height: 320.2 }, iframe.contentWindow);
    expect(iframe.style.height).toBe("321px");
    tell({ height: 1e9 }, iframe.contentWindow);
    expect(iframe.style.height).toBe("4000px");
  });

  it("is drawn from the host's own frame page when it has one, sent its document once that's ready", () => {
    render(
      <RichHostProvider host={{ customFrame: "deskframe://localhost/" }}>
        <WfCustom html="<p>hi</p>" frames={{}} />
      </RichHostProvider>,
    );
    const iframe = drawn();
    expect(iframe.getAttribute("src")).toBe("deskframe://localhost/");
    expect(iframe.hasAttribute("srcdoc")).toBe(false);
    expect(iframe.getAttribute("sandbox")).toBe("allow-scripts");
    const post = vi.spyOn(iframe.contentWindow!, "postMessage");
    tell({ ready: "page" }, iframe.contentWindow);
    expect(post).toHaveBeenCalledWith({ html: customDocument("<p>hi</p>") }, "*");
  });
});
