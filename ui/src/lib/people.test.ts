import { describe, expect, it } from "vitest";
import { optionText, personOptions, selfFirst } from "./people";

const ALICE = "11111111-1111-1111-1111-111111111111";
const OTHER_ALICE = "22222222-2222-2222-2222-222222222222";
const BOB = "33333333-3333-3333-3333-333333333333";

describe("personOptions", () => {
  it("tells people who share a name apart by their ids when emails aren't readable", () => {
    expect(
      personOptions([
        { id: ALICE, display_name: "Alice" },
        { id: OTHER_ALICE, display_name: "Alice" },
        { id: BOB, display_name: "Bob" },
      ]),
    ).toEqual([
      { value: ALICE, label: "Alice", sub: "11111111" },
      { value: OTHER_ALICE, label: "Alice", sub: "22222222" },
      { value: BOB, label: "Bob", sub: undefined },
    ]);
  });

  it("shows an email where there is one, and an id for someone with no name", () => {
    expect(
      personOptions([
        { id: ALICE, display_name: "Alice", email: "alice@example.com" },
        { id: BOB, display_name: "", email: null },
      ]),
    ).toEqual([
      { value: ALICE, label: "Alice", sub: "alice@example.com" },
      { value: BOB, label: BOB, sub: undefined },
    ]);
  });
});

describe("optionText", () => {
  it("adds what tells an option apart only where there is something", () => {
    expect(optionText({ value: ALICE, label: "Alice", sub: "11111111" })).toBe("Alice (11111111)");
    expect(optionText({ value: BOB, label: "Bob" })).toBe("Bob");
  });
});

describe("selfFirst", () => {
  it("puts the signed-in person ahead of everyone else by name", () => {
    const options = [
      { value: BOB, label: "Bob" },
      { value: OTHER_ALICE, label: "Zed" },
      { value: ALICE, label: "Alice" },
    ];
    expect(selfFirst(options, OTHER_ALICE).map((o) => o.label)).toEqual(["Zed", "Alice", "Bob"]);
    expect(selfFirst(options).map((o) => o.label)).toEqual(["Alice", "Bob", "Zed"]);
  });
});
