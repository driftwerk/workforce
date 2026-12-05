// A crossword: the grid worked out from its entries, filled in letter by
// letter. Checking marks each cell; a letter with its accent missing is close,
// not wrong. Checking a full grid, or revealing it, sends how many words were
// right and which were missed.

import { useRef, useState, type KeyboardEvent } from "react";

import type { CrosswordEntry, CrosswordSpec } from "../learn";
import { crosswordLetters } from "../learn";
import { folded, type Mark } from "../learnText";
import { FinishNote, LearnFrame, MARK_WORD, useFinish } from "./common";

type Dir = CrosswordEntry["dir"];

/** An entry with its number and the cells it runs through. */
interface Placed {
  entry: CrosswordEntry;
  number: number;
  cells: [number, number][];
}

/** Each entry placed on the grid. */
export function placed(spec: CrosswordSpec): Placed[] {
  return spec.entries.map((entry) => ({
    entry,
    number: spec.grid.numbers[entry.row]?.[entry.col] ?? 0,
    cells: crosswordLetters(entry.answer).map((_, i): [number, number] =>
      entry.dir === "down" ? [entry.row + i, entry.col] : [entry.row, entry.col + i],
    ),
  }));
}

/** How a typed letter compares with the grid's: the same, the same without
 *  its accent, or not. */
export function markLetter(given: string, want: string): Mark {
  if (!given) return "wrong";
  if (given.normalize("NFC").toLocaleUpperCase() === want.normalize("NFC").toLocaleUpperCase()) return "right";
  return folded(given) === folded(want) ? "close" : "wrong";
}

/** What went back for a finished crossword. An entry counts as right when
 *  every one of its cells is right or close (an accent slip still finds the
 *  word); `entered` is what was typed before any reveal. */
export function crosswordResult(
  spec: CrosswordSpec,
  entered: readonly (readonly string[])[],
  revealed: boolean,
): { summary: string; values: Record<string, string | number | boolean | string[]> } {
  const all = placed(spec);
  const missed = all.filter((p) => p.cells.some(([r, c]) => markLetter(entered[r]?.[c] ?? "", spec.grid.cells[r]![c]!) === "wrong"));
  const right = all.length - missed.length;
  const summary =
    `Crossword: ${right} of ${all.length} ${revealed ? "right; revealed" : "words right"}.` +
    (missed.length ? ` Missed: ${missed.map((p) => `${p.entry.answer.toLocaleUpperCase()} (${p.entry.clue})`).join(", ")}.` : "");
  return {
    summary,
    values: {
      exercise: "crossword",
      right,
      total: all.length,
      missed: missed.map((p) => p.entry.answer.toLocaleUpperCase()),
      revealed,
    },
  };
}

const MOVES: Record<string, [number, number, Dir]> = {
  ArrowUp: [-1, 0, "down"],
  ArrowDown: [1, 0, "down"],
  ArrowLeft: [0, -1, "across"],
  ArrowRight: [0, 1, "across"],
};

export function Crossword({ spec }: { spec: CrosswordSpec }) {
  const { grid } = spec;
  const { done, sending, canSend, failed, finish } = useFinish();
  const entries = placed(spec);
  const [letters, setLetters] = useState<string[][]>(() => grid.cells.map((row) => row.map(() => "")));
  const [marks, setMarks] = useState<(Mark | null)[][] | null>(null);
  const [cursor, setCursor] = useState<[number, number] | null>(null);
  const [dir, setDir] = useState<Dir>("across");
  const [revealed, setRevealed] = useState(false);
  const [finished, setFinished] = useState(false);
  const [unfilled, setUnfilled] = useState(false);
  const inputs = useRef<(HTMLInputElement | null)[][]>(grid.cells.map((row) => row.map(() => null)));
  // The cell current before a press, read on click: focus moves the cursor first.
  const before = useRef<string | null>(null);
  // What went, kept for a retry: after a reveal the grid no longer shows what was typed.
  const sent = useRef<ReturnType<typeof crosswordResult> | null>(null);
  const locked = done || finished;

  const isLetter = (r: number, c: number) => !!grid.cells[r]?.[c];
  const entryAt = (r: number, c: number, d: Dir) =>
    entries.find((p) => p.entry.dir === d && p.cells.some(([er, ec]) => er === r && ec === c));
  const active = cursor ? (entryAt(cursor[0], cursor[1], dir) ?? entryAt(cursor[0], cursor[1], dir === "across" ? "down" : "across")) : undefined;
  const activeDir = active?.entry.dir ?? dir;
  const inActive = (r: number, c: number) => !!active?.cells.some(([er, ec]) => er === r && ec === c);

  const focus = (r: number, c: number) => {
    setCursor([r, c]);
    inputs.current[r]?.[c]?.focus();
  };

  const onFocus = (r: number, c: number) => {
    setCursor([r, c]);
    if (!entryAt(r, c, dir)) setDir(dir === "across" ? "down" : "across");
  };

  const onClick = (r: number, c: number) => {
    const was = before.current ?? (cursor ? `${cursor[0]},${cursor[1]}` : null);
    before.current = null;
    const across = entryAt(r, c, "across");
    const down = entryAt(r, c, "down");
    if (was === `${r},${c}`) {
      // A second click on the same cell turns the other way, where there is one.
      if (across && down) setDir(activeDir === "across" ? "down" : "across");
    } else {
      const startsAcross = across?.entry.row === r && across.entry.col === c;
      const startsDown = down?.entry.row === r && down.entry.col === c;
      if (startsDown && !startsAcross) setDir("down");
      else if (startsAcross && !startsDown) setDir("across");
      else if (!entryAt(r, c, dir)) setDir(across ? "across" : "down");
    }
    setCursor([r, c]);
  };

  /** The next (or previous) cell of the active entry from `r, c`. */
  const step = (r: number, c: number, by: 1 | -1): [number, number] | null => {
    if (!active) return null;
    const i = active.cells.findIndex(([er, ec]) => er === r && ec === c);
    return active.cells[i + by] ?? null;
  };

  const put = (r: number, c: number, ch: string) => {
    setLetters((ls) => ls.map((row, i) => (i === r ? row.map((x, j) => (j === c ? ch : x)) : row)));
    setMarks((ms) => ms && ms.map((row, i) => (i === r ? row.map((x, j) => (j === c ? null : x)) : row)));
    setUnfilled(false);
  };

  const onChange = (r: number, c: number, value: string) => {
    if (locked) return;
    let typed = [...value.normalize("NFC").toLocaleUpperCase()].filter((ch) => /\p{L}/u.test(ch));
    // Typed beside the letter already there: drop that one, whichever side.
    const had = letters[r]![c];
    if (had && typed.length > 1) {
      const i = typed.indexOf(had);
      if (i >= 0) typed = [...typed.slice(0, i), ...typed.slice(i + 1)];
    }
    const ch = typed[typed.length - 1];
    if (!ch) {
      if (!value) put(r, c, "");
      return;
    }
    put(r, c, ch);
    const next = step(r, c, 1);
    if (next) focus(next[0], next[1]);
  };

  const onKey = (e: KeyboardEvent<HTMLInputElement>, r: number, c: number) => {
    if (e.key === "Backspace") {
      if (locked) return;
      e.preventDefault();
      if (letters[r]![c]) put(r, c, "");
      else {
        const back = step(r, c, -1);
        if (back) {
          put(back[0], back[1], "");
          focus(back[0], back[1]);
        }
      }
      return;
    }
    const move = MOVES[e.key];
    if (!move) return;
    e.preventDefault();
    const [dr, dc, d] = move;
    if (entryAt(r, c, d)) setDir(d);
    // To the next letter cell that way, over any blocks.
    for (let nr = r + dr, nc = c + dc; nr >= 0 && nc >= 0 && nr < grid.rows && nc < grid.cols; nr += dr, nc += dc)
      if (isLetter(nr, nc)) {
        focus(nr, nc);
        return;
      }
  };

  const send = (entered: string[][], didReveal: boolean) => {
    if (sent.current || done) return;
    const result = crosswordResult(spec, entered, didReveal);
    sent.current = result;
    setFinished(true);
    void finish(result.summary, result.values);
  };

  const check = () => {
    setMarks(grid.cells.map((row, r) => row.map((want, c) => (want && letters[r]![c] ? markLetter(letters[r]![c]!, want) : want ? "wrong" : null))));
    const full = grid.cells.every((row, r) => row.every((want, c) => !want || !!letters[r]![c]));
    setUnfilled(!full);
    if (full) send(letters, false);
  };

  const reveal = () => {
    const entered = letters;
    setMarks(grid.cells.map((row, r) => row.map((want, c) => (want ? markLetter(entered[r]![c]!, want) : null))));
    setLetters(grid.cells.map((row) => row.map((want) => want ?? "")));
    setRevealed(true);
    send(entered, true);
  };

  const numberOf = (p: Placed) => p.number;
  const across = entries.filter((p) => p.entry.dir === "across").sort((a, b) => numberOf(a) - numberOf(b));
  const down = entries.filter((p) => p.entry.dir === "down").sort((a, b) => numberOf(a) - numberOf(b));

  const label = (r: number, c: number) => {
    const clues = entries
      .filter((p) => p.entry.row === r && p.entry.col === c)
      .map((p) => `${p.number} ${p.entry.dir}`)
      .join(", ");
    const m = marks?.[r]?.[c];
    return `Row ${r + 1}, column ${c + 1}${clues ? `, ${clues}` : ""}${m ? `, ${MARK_WORD[m]}` : ""}`;
  };

  const clueList = (title: string, list: Placed[]) => (
    <div className="wf-learn-xw-clues">
      <div className="wf-learn-kicker">{title}</div>
      <ol>
        {list.map((p) => (
          <li key={`${p.entry.dir}${p.number}`}>
            <button
              type="button"
              className={`wf-learn-xw-clue${active === p ? " wf-learn-xw-clue-on" : ""}`}
              aria-current={active === p ? "true" : undefined}
              onClick={() => {
                setDir(p.entry.dir);
                const [r, c] = p.cells[0]!;
                focus(r, c);
              }}
            >
              <b>{p.number}</b> {p.entry.clue}
              <span className="wf-learn-note"> ({p.cells.length})</span>
            </button>
          </li>
        ))}
      </ol>
    </div>
  );

  return (
    <LearnFrame spec={spec} extra={`${entries.length} words`}>
      <div className="wf-learn-xw-body">
        <div className="wf-learn-xw-grid" style={{ gridTemplateColumns: `repeat(${grid.cols}, minmax(0, 36px))` }} lang={spec.lang}>
          {grid.cells.map((row, r) =>
            row.map((want, c) => {
              if (!want) return <div key={`${r},${c}`} className="wf-learn-xw-block" aria-hidden="true" />;
              const m = marks?.[r]?.[c];
              const n = grid.numbers[r]?.[c];
              const here = cursor?.[0] === r && cursor[1] === c;
              return (
                <div
                  key={`${r},${c}`}
                  className={`wf-learn-xw-cell${inActive(r, c) ? " wf-learn-xw-on" : ""}${here ? " wf-learn-xw-here" : ""}${m ? ` wf-learn-${m}` : ""}`}
                  title={m ? MARK_WORD[m] : undefined}
                >
                  {n && <span className="wf-learn-xw-num" aria-hidden="true">{n}</span>}
                  <input
                    ref={(el) => {
                      inputs.current[r]![c] = el;
                    }}
                    className="wf-learn-xw-input"
                    aria-label={label(r, c)}
                    value={letters[r]![c]}
                    readOnly={locked}
                    autoComplete="off"
                    autoCapitalize="characters"
                    autoCorrect="off"
                    spellCheck={false}
                    onMouseDown={() => {
                      before.current = cursor ? `${cursor[0]},${cursor[1]}` : null;
                    }}
                    onFocus={() => onFocus(r, c)}
                    onClick={() => onClick(r, c)}
                    onChange={(e) => onChange(r, c, e.target.value)}
                    onKeyDown={(e) => onKey(e, r, c)}
                  />
                  {m && m !== "right" && (
                    <span className="wf-learn-xw-mark" aria-hidden="true">
                      {m === "close" ? "~" : "×"}
                    </span>
                  )}
                </div>
              );
            }),
          )}
        </div>
        <div className="wf-learn-xw-lists">
          {across.length > 0 && clueList("Across", across)}
          {down.length > 0 && clueList("Down", down)}
        </div>
      </div>
      {revealed && <div className="wf-learn-note">Answers revealed: the marks show what you had.</div>}
      {unfilled && !locked && <div className="wf-learn-note">Fill every square, then check again to send it.</div>}
      {!locked && (
        <div className="wf-learn-row">
          <button type="button" className="wf-learn-btn wf-learn-primary" onClick={check}>
            Check
          </button>
          <button type="button" className="wf-learn-btn" onClick={reveal}>
            Reveal
          </button>
        </div>
      )}
      {finished && failed && !sending && (
        <button
          type="button"
          className="wf-learn-btn wf-learn-primary"
          onClick={() => {
            if (sent.current) void finish(sent.current.summary, sent.current.values);
          }}
        >
          Send again
        </button>
      )}
      {sending && <div className="wf-learn-note">Sending…</div>}
      {(finished || done) && <FinishNote done={done} canSend={canSend} failed={failed} />}
    </LearnFrame>
  );
}
