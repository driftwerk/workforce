// Marking a learner's words against the expected ones. Case and punctuation
// never count; a missing or wrong accent is "close", not wrong, so the learner
// is told about it without failing the answer.

/** How close an answer came. */
export type Mark = "right" | "close" | "wrong";

const PUNCTUATION = /[.,!?;:¡¿"“”‘’«»()…—–]/g;

/** `s` as compared: lower case, punctuation gone, spaces collapsed, an
 *  apostrophe made one kind. Accents kept. */
export const plain = (s: string): string =>
  s
    .normalize("NFC")
    .toLocaleLowerCase()
    .replace(/[’`]/g, "'")
    .replace(PUNCTUATION, " ")
    .replace(/\s+/g, " ")
    .trim();

/** `plain(s)` without its accents. */
export const folded = (s: string): string =>
  plain(s)
    .normalize("NFD")
    .replace(/\p{M}/gu, "")
    .normalize("NFC");

/** How `given` compares with the best of `accepted`. */
export function mark(given: string, accepted: readonly string[]): Mark {
  const p = plain(given);
  if (!p) return "wrong";
  if (accepted.some((a) => plain(a) === p)) return "right";
  const f = folded(given);
  return accepted.some((a) => folded(a) === f) ? "close" : "wrong";
}

/** A word of the expected text and how the learner's answer had it. */
export interface WordMark {
  /** The expected word as written, punctuation and all. */
  word: string;
  mark: Mark;
}

/** Each word of `expected`, marked by whether `given` has it (in order):
 *  as written, without its accents, or not at all. Words `given` has that
 *  `expected` doesn't are `extra`. */
export function markWords(expected: string, given: string): { words: WordMark[]; extra: string[] } {
  const want = expected.split(/\s+/).filter((w) => plain(w));
  const got = given.split(/\s+/).filter((w) => plain(w));
  const a = want.map(folded);
  const b = got.map(folded);
  // Longest common subsequence over the words without accents, so a word
  // with a slipped accent still lines up.
  const dp = Array.from({ length: a.length + 1 }, () => Array<number>(b.length + 1).fill(0));
  for (let i = a.length - 1; i >= 0; i--)
    for (let j = b.length - 1; j >= 0; j--) dp[i]![j] = a[i] === b[j] ? dp[i + 1]![j + 1]! + 1 : Math.max(dp[i + 1]![j]!, dp[i]![j + 1]!);
  const words: WordMark[] = [];
  const extra: string[] = [];
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    if (a[i] === b[j]) {
      words.push({ word: want[i]!, mark: plain(want[i]!) === plain(got[j]!) ? "right" : "close" });
      i++;
      j++;
    } else if (dp[i + 1]![j]! >= dp[i]![j + 1]!) {
      words.push({ word: want[i]!, mark: "wrong" });
      i++;
    } else {
      extra.push(got[j]!);
      j++;
    }
  }
  for (; i < a.length; i++) words.push({ word: want[i]!, mark: "wrong" });
  for (; j < b.length; j++) extra.push(got[j]!);
  return { words, extra };
}

/** A score out of 100 for marked words: a close word counts half. */
export const score = (words: readonly WordMark[]): number =>
  words.length ? Math.round((100 * words.reduce((n, w) => n + (w.mark === "right" ? 1 : w.mark === "close" ? 0.5 : 0), 0)) / words.length) : 0;

/** A small deterministic generator, so a block shuffles the same way every
 *  time it is drawn (a re-render must not reshuffle under the learner). */
function seeded(seed: string): () => number {
  let h = 1779033703 ^ seed.length;
  for (let i = 0; i < seed.length; i++) {
    h = Math.imul(h ^ seed.charCodeAt(i), 3432918353);
    h = (h << 13) | (h >>> 19);
  }
  return () => {
    h = Math.imul(h ^ (h >>> 16), 2246822507);
    h = Math.imul(h ^ (h >>> 13), 3266489909);
    h ^= h >>> 16;
    return (h >>> 0) / 4294967296;
  };
}

/** `items` shuffled by `seed`, never left in their own order when they could
 *  be in another. */
export function shuffled<T>(items: readonly T[], seed: string): T[] {
  const random = seeded(seed);
  const out = [...items];
  for (let attempt = 0; attempt < 5; attempt++) {
    for (let i = out.length - 1; i > 0; i--) {
      const j = Math.floor(random() * (i + 1));
      [out[i], out[j]] = [out[j]!, out[i]!];
    }
    if (out.some((x, i) => x !== items[i])) return out;
  }
  // Every shuffle came back as it was: rotate by one.
  return out.length > 1 ? [...out.slice(1), out[0]!] : out;
}
