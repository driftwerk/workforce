// The wf-learn block: exercises a teaching agent sets in a chat, one kind per
// block. Each spec is validated here, before anything draws it: a spec this
// rejects falls back to its code block, as every rich block does. A finished
// exercise goes back to the agent through the host's `submitForm`, once, with
// a summary a person would write and its results as plain values.

import type { Validated } from "./spec";

export type LearnKind =
  | "cards"
  | "quiz"
  | "cloze"
  | "match"
  | "order"
  | "qa"
  | "correction"
  | "conjugate"
  | "dictation"
  | "speak"
  | "video"
  | "crossword"
  | "plan"
  | "progress";

export const LEARN_KINDS: readonly LearnKind[] = [
  "cards",
  "quiz",
  "cloze",
  "match",
  "order",
  "qa",
  "correction",
  "conjugate",
  "dictation",
  "speak",
  "video",
  "crossword",
  "plan",
  "progress",
];

/** What every kind may carry. */
interface LearnBase {
  title?: string;
  /** The language being learnt, as a BCP 47 tag (`pt-BR`): what words are
   *  spoken and heard in. */
  lang?: string;
  /** One line under the title. */
  note?: string;
}

export interface Flashcard {
  front: string;
  back: string;
  /** Under the front: pronunciation, gender. */
  hint?: string;
  /** On the back: the word in a sentence, and that sentence translated. */
  example?: string;
  example_translation?: string;
}

export interface CardsSpec extends LearnBase {
  kind: "cards";
  cards: Flashcard[];
}

export interface QuizQuestion {
  prompt: string;
  options: string[];
  /** The index in `options` of the right one. */
  answer: number;
  /** Shown once it's answered. */
  explain?: string;
}

export interface QuizSpec extends LearnBase {
  kind: "quiz";
  questions: QuizQuestion[];
}

/** A piece of a cloze sentence: words as they are, or a gap. */
export type ClozePart = string | { answers: string[] };

export interface ClozeSpec extends LearnBase {
  kind: "cloze";
  /** The sentence with each gap as `[[answer]]`, or `[[answer|other answer]]`. */
  text: string;
  parts: ClozePart[];
  translation?: string;
  explain?: string;
}

export interface MatchSpec extends LearnBase {
  kind: "match";
  pairs: [string, string][];
}

export interface OrderSpec extends LearnBase {
  kind: "order";
  /** The sentence (or word) to rebuild. */
  answer: string;
  /** Rebuild it from its words (a sentence) or its letters (an anagram). */
  by: "word" | "letter";
  /** What it means, or a clue. */
  prompt?: string;
  explain?: string;
}

export interface QaSpec extends LearnBase {
  kind: "qa";
  question: string;
  translation?: string;
  placeholder?: string;
}

export interface CorrectionSpec extends LearnBase {
  kind: "correction";
  original: string;
  corrected: string;
  /** One reason a line. */
  notes?: string[];
}

export interface ConjugateForm {
  person: string;
  form: string;
  /** Shown filled in, not asked. */
  shown?: boolean;
}

export interface ConjugateSpec extends LearnBase {
  kind: "conjugate";
  verb: string;
  tense: string;
  forms: ConjugateForm[];
  explain?: string;
}

export interface DictationSpec extends LearnBase {
  kind: "dictation";
  text: string;
  translation?: string;
  explain?: string;
}

export interface SpeakSpec extends LearnBase {
  kind: "speak";
  text: string;
  translation?: string;
  tip?: string;
}

export interface VideoSpec extends LearnBase {
  kind: "video";
  title: string;
  /** A video file in the conversation. */
  artifact_id?: string;
  /** Its subtitles, a WebVTT file: each cue's first line in the language
   *  learnt, its second the translation. */
  subtitles_artifact_id?: string;
  /** A video elsewhere, opened in the browser. */
  url?: string;
  minutes?: number;
  /** Asked once it's watched. */
  questions?: string[];
}

export interface CrosswordEntry {
  answer: string;
  clue: string;
  row: number;
  col: number;
  dir: "across" | "down";
}

/** A crossword's grid, worked out from its entries: each cell's letter, or
 *  null for a block, and the number shown in an entry's first cell. */
export interface CrosswordGrid {
  rows: number;
  cols: number;
  cells: (string | null)[][];
  numbers: (number | null)[][];
}

export interface CrosswordSpec extends LearnBase {
  kind: "crossword";
  entries: CrosswordEntry[];
  grid: CrosswordGrid;
}

export interface PlanItem {
  label: string;
  detail?: string;
  done?: boolean;
}

export interface PlanSpec extends LearnBase {
  kind: "plan";
  items: PlanItem[];
}

export interface ProgressStat {
  label: string;
  value: string | number;
}

export interface ProgressSpec extends LearnBase {
  kind: "progress";
  stats: ProgressStat[];
  better?: string[];
  next?: string[];
}

export type LearnSpec =
  | CardsSpec
  | QuizSpec
  | ClozeSpec
  | MatchSpec
  | OrderSpec
  | QaSpec
  | CorrectionSpec
  | ConjugateSpec
  | DictationSpec
  | SpeakSpec
  | VideoSpec
  | CrosswordSpec
  | PlanSpec
  | ProgressSpec;

export const MAX_CARDS = 40;
export const MAX_QUESTIONS = 20;
export const MAX_QUIZ_OPTIONS = 6;
export const MAX_PAIRS = 8;
export const MAX_GAPS = 10;
export const MAX_FORMS = 10;
export const MAX_ORDER_TILES = 16;
export const MAX_CROSSWORD = 13;
export const MAX_ENTRIES = 16;
export const MAX_LIST = 12;
export const MAX_TEXT = 600;

const ARTIFACT_ID = /^art_[0-9a-f]{32}$/;

class Bad extends Error {}

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);

/** A required string, trimmed, non-empty, at most `max` characters. */
function text(o: Record<string, unknown>, key: string, max = MAX_TEXT): string {
  const v = o[key];
  if (typeof v !== "string" || !v.trim()) throw new Bad(`"${key}" must be a non-empty string`);
  if (v.length > max) throw new Bad(`"${key}" is longer than ${max} characters`);
  return v.trim();
}

/** An optional string: undefined when absent or blank. */
function optText(o: Record<string, unknown>, key: string, max = MAX_TEXT): string | undefined {
  if (o[key] === undefined || o[key] === null) return undefined;
  if (typeof o[key] === "string" && !(o[key] as string).trim()) return undefined;
  return text(o, key, max);
}

/** A required array of 1 to `max` items. */
function list(o: Record<string, unknown>, key: string, max: number, min = 1): unknown[] {
  const v = o[key];
  if (!Array.isArray(v)) throw new Bad(`"${key}" must be an array`);
  if (v.length < min) throw new Bad(`"${key}" needs at least ${min}`);
  if (v.length > max) throw new Bad(`"${key}" has more than ${max}`);
  return v;
}

/** An optional array of strings. */
function optStrings(o: Record<string, unknown>, key: string, max = MAX_LIST): string[] | undefined {
  if (o[key] === undefined || o[key] === null) return undefined;
  return list(o, key, max, 0).map((item, i) => {
    if (typeof item !== "string" || !item.trim()) throw new Bad(`"${key}"[${i}] must be a non-empty string`);
    return item.trim();
  });
}

function base(o: Record<string, unknown>): LearnBase {
  const lang = optText(o, "lang", 20);
  if (lang !== undefined && !/^[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8})*$/.test(lang)) throw new Bad(`"lang" must be a language tag such as pt-BR`);
  return { title: optText(o, "title", 120), lang, note: optText(o, "note", 240) };
}

const strip = <T extends object>(spec: T): T =>
  Object.fromEntries(Object.entries(spec).filter(([, v]) => v !== undefined)) as T;

/** A cloze sentence split into words and gaps. */
export function clozeParts(sentence: string): ClozePart[] {
  const parts: ClozePart[] = [];
  const re = /\[\[([^\]]*)\]\]/g;
  let at = 0;
  for (let m = re.exec(sentence); m; m = re.exec(sentence)) {
    if (m.index > at) parts.push(sentence.slice(at, m.index));
    const answers = m[1]!
      .split("|")
      .map((a) => a.trim())
      .filter(Boolean);
    if (!answers.length) throw new Bad("a gap [[…]] has no answer in it");
    parts.push({ answers });
    at = m.index + m[0].length;
  }
  if (at < sentence.length) parts.push(sentence.slice(at));
  return parts;
}

/** The letters of a crossword answer, as the grid holds them: upper case,
 *  accents kept. */
export const crosswordLetters = (answer: string): string[] => [...answer.normalize("NFC").toLocaleUpperCase().replace(/[\s-]/g, "")];

/** A crossword's grid from its entries; throws when two entries disagree on
 *  a cell or one runs off the largest grid. */
export function crosswordGrid(entries: CrosswordEntry[]): CrosswordGrid {
  let rows = 0;
  let cols = 0;
  for (const e of entries) {
    const n = crosswordLetters(e.answer).length;
    rows = Math.max(rows, e.dir === "down" ? e.row + n : e.row + 1);
    cols = Math.max(cols, e.dir === "across" ? e.col + n : e.col + 1);
  }
  if (rows > MAX_CROSSWORD || cols > MAX_CROSSWORD) throw new Bad(`the crossword is larger than ${MAX_CROSSWORD}×${MAX_CROSSWORD}`);
  const cells: (string | null)[][] = Array.from({ length: rows }, () => Array<string | null>(cols).fill(null));
  const numbers: (number | null)[][] = Array.from({ length: rows }, () => Array<number | null>(cols).fill(null));
  for (const e of entries) {
    crosswordLetters(e.answer).forEach((ch, i) => {
      const r = e.dir === "down" ? e.row + i : e.row;
      const c = e.dir === "across" ? e.col + i : e.col;
      const was = cells[r]![c];
      if (was !== null && was !== ch) throw new Bad(`"${e.answer}" and another entry disagree at row ${r}, column ${c}`);
      cells[r]![c] = ch;
    });
  }
  // Numbered in reading order, one number per starting cell.
  const starts = new Set(entries.map((e) => `${e.row},${e.col}`));
  let n = 0;
  for (let r = 0; r < rows; r++)
    for (let c = 0; c < cols; c++) if (starts.has(`${r},${c}`)) numbers[r]![c] = ++n;
  return { rows, cols, cells, numbers };
}

function validateKind(o: Record<string, unknown>): LearnSpec {
  const kind = o.kind;
  const b = base(o);
  switch (kind) {
    case "cards":
      return strip({
        ...b,
        kind,
        cards: list(o, "cards", MAX_CARDS).map((c, i) => {
          if (!isObject(c)) throw new Bad(`cards[${i}] must be an object`);
          return strip({
            front: text(c, "front", 200),
            back: text(c, "back", 200),
            hint: optText(c, "hint", 200),
            example: optText(c, "example", 300),
            example_translation: optText(c, "example_translation", 300),
          });
        }),
      });
    case "quiz":
      return strip({
        ...b,
        kind,
        questions: list(o, "questions", MAX_QUESTIONS).map((q, i) => {
          if (!isObject(q)) throw new Bad(`questions[${i}] must be an object`);
          const options = list(q, "options", MAX_QUIZ_OPTIONS, 2).map((opt, j) => {
            if (typeof opt !== "string" || !opt.trim()) throw new Bad(`questions[${i}].options[${j}] must be a non-empty string`);
            return opt.trim();
          });
          const answer = q.answer;
          if (typeof answer !== "number" || !Number.isInteger(answer) || answer < 0 || answer >= options.length)
            throw new Bad(`questions[${i}].answer must be the index of one of its options`);
          return strip({ prompt: text(q, "prompt", 300), options, answer, explain: optText(q, "explain") });
        }),
      });
    case "cloze": {
      const sentence = text(o, "text");
      const parts = clozeParts(sentence);
      const gaps = parts.filter((p) => typeof p !== "string").length;
      if (!gaps) throw new Bad(`"text" has no gap: mark each one as [[answer]]`);
      if (gaps > MAX_GAPS) throw new Bad(`"text" has more than ${MAX_GAPS} gaps`);
      return strip({ ...b, kind, text: sentence, parts, translation: optText(o, "translation"), explain: optText(o, "explain") });
    }
    case "match": {
      const pairs = list(o, "pairs", MAX_PAIRS, 2).map((p, i): [string, string] => {
        if (!Array.isArray(p) || p.length !== 2 || p.some((s) => typeof s !== "string" || !s.trim()))
          throw new Bad(`pairs[${i}] must be two non-empty strings`);
        return [(p[0] as string).trim(), (p[1] as string).trim()];
      });
      const words = pairs.flat().map((w) => w.toLocaleLowerCase());
      if (new Set(words).size !== words.length) throw new Bad("every word in pairs must be different");
      return strip({ ...b, kind, pairs });
    }
    case "order": {
      const answer = text(o, "answer", 300);
      const by = o.by === undefined ? "word" : o.by;
      if (by !== "word" && by !== "letter") throw new Bad(`"by" must be "word" or "letter"`);
      const tiles = by === "word" ? answer.split(/\s+/) : [...answer.replace(/\s+/g, "")];
      if (tiles.length < 2) throw new Bad(`"answer" needs at least two ${by}s to put in order`);
      if (tiles.length > MAX_ORDER_TILES) throw new Bad(`"answer" has more than ${MAX_ORDER_TILES} ${by}s`);
      return strip({ ...b, kind, answer, by, prompt: optText(o, "prompt", 300), explain: optText(o, "explain") });
    }
    case "qa":
      return strip({
        ...b,
        kind,
        question: text(o, "question", 300),
        translation: optText(o, "translation", 300),
        placeholder: optText(o, "placeholder", 120),
      });
    case "correction":
      return strip({ ...b, kind, original: text(o, "original"), corrected: text(o, "corrected"), notes: optStrings(o, "notes") });
    case "conjugate":
      return strip({
        ...b,
        kind,
        verb: text(o, "verb", 60),
        tense: text(o, "tense", 60),
        forms: list(o, "forms", MAX_FORMS).map((f, i) => {
          if (!isObject(f)) throw new Bad(`forms[${i}] must be an object`);
          if (f.shown !== undefined && typeof f.shown !== "boolean") throw new Bad(`forms[${i}].shown must be true or false`);
          return strip({ person: text(f, "person", 40), form: text(f, "form", 60), shown: f.shown === true ? true : undefined });
        }),
        explain: optText(o, "explain"),
      });
    case "dictation":
      return strip({ ...b, kind, text: text(o, "text", 300), translation: optText(o, "translation", 300), explain: optText(o, "explain") });
    case "speak":
      return strip({ ...b, kind, text: text(o, "text", 300), translation: optText(o, "translation", 300), tip: optText(o, "tip") });
    case "video": {
      const artifact = optText(o, "artifact_id", 40);
      const subtitles = optText(o, "subtitles_artifact_id", 40);
      const url = optText(o, "url", 2000);
      if (!artifact === !url) throw new Bad(`a video needs exactly one of "artifact_id" and "url"`);
      for (const [key, id] of [
        ["artifact_id", artifact],
        ["subtitles_artifact_id", subtitles],
      ] as const)
        if (id !== undefined && !ARTIFACT_ID.test(id)) throw new Bad(`"${key}" must be an artifact id you were given`);
      if (subtitles && !artifact) throw new Bad(`"subtitles_artifact_id" goes with "artifact_id"`);
      if (url !== undefined && !/^https:\/\//i.test(url)) throw new Bad(`"url" must be an https address`);
      const minutes = o.minutes;
      if (minutes !== undefined && (typeof minutes !== "number" || !(minutes > 0) || minutes > 600)) throw new Bad(`"minutes" must be a number of minutes`);
      return strip({
        ...b,
        kind,
        title: text(o, "title", 120),
        artifact_id: artifact,
        subtitles_artifact_id: subtitles,
        url,
        minutes: minutes as number | undefined,
        questions: optStrings(o, "questions", 8),
      });
    }
    case "crossword": {
      const entries = list(o, "entries", MAX_ENTRIES, 2).map((e, i): CrosswordEntry => {
        if (!isObject(e)) throw new Bad(`entries[${i}] must be an object`);
        const row = e.row;
        const col = e.col;
        if (typeof row !== "number" || !Number.isInteger(row) || row < 0) throw new Bad(`entries[${i}].row must be a whole number from 0`);
        if (typeof col !== "number" || !Number.isInteger(col) || col < 0) throw new Bad(`entries[${i}].col must be a whole number from 0`);
        if (e.dir !== "across" && e.dir !== "down") throw new Bad(`entries[${i}].dir must be "across" or "down"`);
        const answer = text(e, "answer", MAX_CROSSWORD + 4);
        if (crosswordLetters(answer).length < 2) throw new Bad(`entries[${i}].answer needs at least two letters`);
        return { answer, clue: text(e, "clue", 160), row, col, dir: e.dir };
      });
      return strip({ ...b, kind, entries, grid: crosswordGrid(entries) });
    }
    case "plan":
      return strip({
        ...b,
        kind,
        items: list(o, "items", MAX_LIST).map((it, i) => {
          if (!isObject(it)) throw new Bad(`items[${i}] must be an object`);
          if (it.done !== undefined && typeof it.done !== "boolean") throw new Bad(`items[${i}].done must be true or false`);
          return strip({ label: text(it, "label", 100), detail: optText(it, "detail", 400), done: it.done === true ? true : undefined });
        }),
      });
    case "progress":
      return strip({
        ...b,
        kind,
        stats: list(o, "stats", 6).map((s, i) => {
          if (!isObject(s)) throw new Bad(`stats[${i}] must be an object`);
          const value = s.value;
          if (typeof value !== "number" && (typeof value !== "string" || !value.trim())) throw new Bad(`stats[${i}].value must be a number or a short text`);
          return { label: text(s, "label", 60), value: typeof value === "string" ? value.trim().slice(0, 24) : value };
        }),
        better: optStrings(o, "better", 6),
        next: optStrings(o, "next", 6),
      });
    default:
      throw new Bad(`"kind" must be one of ${LEARN_KINDS.join(", ")}`);
  }
}

/** A wf-learn payload as a spec, or why it isn't one. */
export function validateLearn(value: unknown): Validated<LearnSpec> {
  if (!isObject(value)) return { ok: false, error: "a wf-learn block must be a JSON object" };
  try {
    return { ok: true, spec: validateKind(value) };
  } catch (e) {
    if (e instanceof Bad) return { ok: false, error: e.message };
    throw e;
  }
}
