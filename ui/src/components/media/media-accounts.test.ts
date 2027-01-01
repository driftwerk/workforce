import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { ListNotes, ModelSelect } from "./media-accounts";
import type { ModelChoice, ModelChoices } from "@/lib/api/my-media";

const speech: ModelChoice = {
  makes: "speech",
  chosen: "voice_2",
  models: [
    { id: "voice_1", name: "voice_1" },
    { id: "voice_2", name: "Voice Two" },
  ],
};

const select = (choice: ModelChoice) =>
  renderToStaticMarkup(
    createElement(ModelSelect, { choice, disabled: false, onChoose: () => {} }),
  );

const listed = (more: Partial<ModelChoices>): string =>
  renderToStaticMarkup(
    createElement(ListNotes, {
      listed: { choices: [], notes: [], readAt: new Date().toISOString(), stale: null, ...more },
    }),
  );

describe("choosing a default model", () => {
  it("offers each listed model and shows the one chosen", () => {
    const html = select(speech);
    expect(html).toContain("voice_1");
    expect(html).toContain('<option value="voice_2" selected="">Voice Two (voice_2)</option>');
  });

  it("still shows a chosen model the provider no longer lists", () => {
    expect(select({ ...speech, chosen: "voice_0" })).toContain("voice_0 (not listed now)");
  });

  it("says when a list is an earlier one, and what the provider leaves out", () => {
    const html = listed({ stale: "it couldn't be reached", notes: ["No list of music models"] });
    expect(html).toContain("Showing an earlier list");
    expect(html).toContain("No list of music models");
    expect(listed({})).not.toContain("earlier list");
  });
});
