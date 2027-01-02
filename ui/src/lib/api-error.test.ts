import { describe, expect, it } from "vitest";
import { apiErrorMessage } from "./api-error";

describe("apiErrorMessage", () => {
  it("gives the hub's own words for a refused change", () => {
    expect(apiErrorMessage(new Error('{"error":"This change was refused."}'))).toBe("This change was refused.");
  });

  it("gives the plain text of anything else", () => {
    expect(apiErrorMessage(new Error("Service unavailable"))).toBe("Service unavailable");
    expect(apiErrorMessage(new Error('{"status":"no"}'))).toBe('{"status":"no"}');
    expect(apiErrorMessage("?")).toBe("Unknown error");
  });
});
