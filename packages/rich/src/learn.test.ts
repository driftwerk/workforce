import { describe, expect, it } from "vitest";

import { clozeParts, crosswordGrid, validateLearn } from "./learn";
import { mark, markWords, score, shuffled } from "./learnText";
import richRs from "../../../crates/common/src/rich.rs?raw";

/** The wf-learn examples the hub teaches (`LEARNING` in crates/common/src/rich.rs),
 *  as the model reads them. */
function taughtExamples(): unknown[] {
  const rs = richRs;
  const start = rs.indexOf('const LEARNING: &str = "');
  expect(start).toBeGreaterThan(-1);
  const body = rs.slice(start + 'const LEARNING: &str = "'.length, rs.indexOf('";', start));
  // A Rust string: `\` at a line's end joins it to the next, leading spaces dropped.
  const text = body.replace(/\\\n\s*/g, "").replace(/\\n/g, "\n").replace(/\\"/g, '"').replace(/\\\\/g, "\\");
  return [...text.matchAll(/```wf-learn\n([\s\S]*?)\n```/g)].map((m) => JSON.parse(m[1]!));
}

describe("validateLearn", () => {
  it("accepts every example the hub teaches", () => {
    const examples = taughtExamples();
    expect(examples.length).toBe(3);
    for (const example of examples) expect(validateLearn(example)).toMatchObject({ ok: true });
  });

  it("rejects an unknown kind and says which there are", () => {
    const v = validateLearn({ kind: "karaoke" });
    expect(v.ok).toBe(false);
    if (!v.ok) expect(v.error).toContain("cards");
  });

  it("holds a quiz's answer to one of its options", () => {
    expect(validateLearn({ kind: "quiz", questions: [{ prompt: "?", options: ["a", "b"], answer: 2 }] }).ok).toBe(false);
    expect(validateLearn({ kind: "quiz", questions: [{ prompt: "?", options: ["a", "b"], answer: 1 }] }).ok).toBe(true);
  });

  it("needs a gap in a cloze, and reads alternatives", () => {
    expect(validateLearn({ kind: "cloze", text: "Sem lacunas." }).ok).toBe(false);
    expect(clozeParts("Eu [[fui|vou]] lá.")).toEqual(["Eu ", { answers: ["fui", "vou"] }, " lá."]);
  });

  it("refuses match pairs that repeat a word", () => {
    expect(validateLearn({ kind: "match", pairs: [["casa", "house"], ["Casa", "home"]] }).ok).toBe(false);
  });

  it("takes a video by exactly one of a file and a link", () => {
    const id = "art_0123456789abcdef0123456789abcdef";
    expect(validateLearn({ kind: "video", title: "T", artifact_id: id }).ok).toBe(true);
    expect(validateLearn({ kind: "video", title: "T", url: "https://example.com/v" }).ok).toBe(true);
    expect(validateLearn({ kind: "video", title: "T", artifact_id: id, url: "https://example.com/v" }).ok).toBe(false);
    expect(validateLearn({ kind: "video", title: "T", url: "http://example.com/v" }).ok).toBe(false);
    expect(validateLearn({ kind: "video", title: "T", artifact_id: "made-up" }).ok).toBe(false);
  });

  it("builds a crossword's grid and refuses entries that disagree", () => {
    const grid = crosswordGrid([
      { answer: "CASA", clue: "house", row: 0, col: 0, dir: "across" },
      { answer: "CAFÉ", clue: "coffee", row: 0, col: 0, dir: "down" },
      { answer: "SOL", clue: "sun", row: 0, col: 2, dir: "down" },
      { answer: "LUA", clue: "moon", row: 2, col: 2, dir: "across" },
    ]);
    expect(grid.rows).toBe(4);
    expect(grid.cols).toBe(5);
    expect(grid.cells[3]![0]).toBe("É");
    expect(grid.cells[1]![1]).toBeNull();
    expect(grid.numbers[0]![0]).toBe(1);
    expect(grid.numbers[0]![2]).toBe(2);
    expect(grid.numbers[2]![2]).toBe(3);
    expect(
      validateLearn({
        kind: "crossword",
        entries: [
          { answer: "CASA", clue: "house", row: 0, col: 0, dir: "across" },
          { answer: "PÃO", clue: "bread", row: 0, col: 0, dir: "down" },
        ],
      }).ok,
    ).toBe(false);
  });
});

describe("marking", () => {
  it("lets case and punctuation pass and calls a missing accent close", () => {
    expect(mark("Fui!", ["fui"])).toBe("right");
    expect(mark("onibus", ["ônibus"])).toBe("close");
    expect(mark("carro", ["ônibus"])).toBe("wrong");
    expect(mark("  ", ["a"])).toBe("wrong");
  });

  it("marks each expected word and scores a close one as half", () => {
    const { words, extra } = markWords("Vou pegar o ônibus às oito.", "vou pegar o onibus as nove oito");
    expect(words.map((w) => w.mark)).toEqual(["right", "right", "right", "close", "close", "right"]);
    expect(extra).toEqual(["nove"]);
    expect(score(words)).toBe(83);
    expect(markWords("Não tenho pão", "não tenho").words[2]).toEqual({ word: "pão", mark: "wrong" });
  });

  it("shuffles the same way every time, never into the same order", () => {
    const words = ["Você", "quer", "tomar", "um", "café", "comigo?"];
    expect(shuffled(words, "seed")).toEqual(shuffled(words, "seed"));
    expect(shuffled(words, "seed")).not.toEqual(words);
    expect([...shuffled(words, "seed")].sort()).toEqual([...words].sort());
    expect(shuffled(["a", "a"], "x")).toEqual(["a", "a"]);
  });
});
