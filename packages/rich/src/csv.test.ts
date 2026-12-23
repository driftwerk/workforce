import { describe, expect, it } from "vitest";

import { csvFilename, toCsv } from "./csv";

describe("toCsv", () => {
  it("quotes commas, quotes, and newlines per RFC 4180", () => {
    const csv = toCsv(["A", "B,x"], [['say "hi"', "line\nbreak"], [null, 7]]);
    expect(csv).toBe(
      "\uFEFF" + 'A,"B,x"\r\n"say ""hi""","line\nbreak"\r\n,7\r\n',
    );
  });

  it("starts with a UTF-8 BOM and uses CRLF endings", () => {
    const csv = toCsv(["A"], [[1]]);
    expect(csv.charCodeAt(0)).toBe(0xfeff);
    expect(csv.endsWith("\r\n")).toBe(true);
  });
});

describe("toCsv formula text", () => {
  const cell = (text: string) => toCsv([], [[text]]).slice(1).split("\r\n").slice(1, -1).join("\r\n");

  it.each([
    "=1+1",
    "+SUM(A1:A9)",
    "-2+3+cmd|' /C calc'!A0",
    "@SUM(1)",
    "  =1+1",
    "\uFEFF=1+1",
    "\u200B@SUM(1)",
    "\0=1+1",
    "＝1+1",
    "＋1",
    "－1",
    "＠SUM(1)",
    "+1-555-0100",
    "- a list item",
    "-inf",
    "+E5",
    "-1:2",
  ])("puts an apostrophe before %j", (text) => {
    expect(cell(text)).toBe(`'${text}`);
  });

  it.each([
    ["x;=1+1;", "x;'=1+1;"],
    ["x\t@SUM(1)", "x\t'@SUM(1)"],
    ["x; -2+3", "x;' -2+3"],
    ["\t=1+1", "'\t'=1+1"],
    ["-1;-2;a=b", "-1;'-2;a=b"],
    ['x;"=1+1;', `"x;'""=1+1;"`],
    ["\t-5", "'\t'-5"],
  ])("checks %j after each cell break", (text, expected) => {
    expect(cell(text)).toBe(expected);
  });

  it.each(["\rtext", "\ntext"])("puts an apostrophe before %j, inside the quotes", (text) => {
    expect(cell(text)).toBe(`"'${text}"`);
  });

  it.each([
    "plain",
    "a@example.com",
    "-",
    "-12.50",
    " -12.50",
    "-1\u00A0234.50",
    "-5%",
    "-£5.00",
    "-1.5e-7",
    "+447700900123",
    "+44 (0)20 7946 0958",
    "'=1+1",
  ])("leaves %j alone", (text) => {
    expect(cell(text)).toBe(text);
  });

  it("covers headers, quotes after defusing, and leaves numbers as numbers", () => {
    expect(toCsv(["=A", "n"], [['=HYPERLINK("x","y")', -5]])).toBe(
      "\uFEFF" + `'=A,n\r\n"'=HYPERLINK(""x"",""y"")",-5\r\n`,
    );
  });
});

describe("csvFilename", () => {
  it("slugs the title and falls back to table.csv", () => {
    expect(csvFilename("Q3 Invoices — Final!")).toBe("q3-invoices-final.csv");
    expect(csvFilename()).toBe("table.csv");
    expect(csvFilename("***")).toBe("table.csv");
  });
});
