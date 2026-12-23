// CSV export of a rendered table view: RFC 4180 quoting, CRLF line endings,
// and a UTF-8 BOM so Excel opens it with the right encoding.

import type { Cell } from "./spec";

// The rule of `crates/core/src/formula_text.rs`: text a spreadsheet could run
// as a formula gets a leading `'`, also after a character that may start a new
// cell on import; signed numbers and phone numbers don't.
const CELL_BREAK = /([;\t\r\n])/;
const FORMULA = /^[\s\p{Cc}\u200b\ufeff]*[=+\-@＝＋－＠]/u;
const FORMULA_AFTER_BREAK = /^[\s\p{Cc}\u200b\ufeff"]*[=+\-@＝＋－＠]/u;
const SIGNED_NUMBER =
  /^[\s\p{Cc}\u200b\ufeff]*[+-](?:[\d \u00a0\u202f.,()%$£€¥]*|\.*\d[\d.]*[eE][+-]?\d+)$/u;

function defuse(text: string): string {
  const [first, ...rest] = text.split(CELL_BREAK);
  const runs = /^[\t\r\n]/.test(text) || (FORMULA.test(first) && !SIGNED_NUMBER.test(first));
  return [
    runs ? `'${first}` : first,
    ...rest.map((piece) => (FORMULA_AFTER_BREAK.test(piece) ? `'${piece}` : piece)),
  ].join("");
}

function field(cell: Cell): string {
  if (cell === null) return "";
  const s = typeof cell === "string" ? defuse(cell) : String(cell);
  return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
}

export function toCsv(header: string[], rows: Cell[][]): string {
  const lines = [header.map(field), ...rows.map((r) => r.map(field))];
  return "\uFEFF" + lines.map((l) => l.join(",")).join("\r\n") + "\r\n";
}

/** Slug a table title into a filename, defaulting to `table.csv`. */
export function csvFilename(title?: string): string {
  const slug = (title ?? "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 60);
  return `${slug || "table"}.csv`;
}

export function csvBlob(csv: string): Blob {
  return new Blob([csv], { type: "text/csv;charset=utf-8" });
}
