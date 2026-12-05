// Fill the gap: a sentence with a box at each gap. Check marks every gap at
// once (an answer with only its accents wrong counts, with the spelling shown),
// then the translation and explanation, and the result goes back. One check.

import { useRef, useState, type KeyboardEvent } from "react";

import type { ClozeSpec } from "../learn";
import { folded, mark, type Mark } from "../learnText";
import { FinishNote, KIND_LABEL, LearnFrame, MARK_WORD, useFinish } from "./common";

/** The accepted answers of each gap, in order. */
export const clozeGaps = (spec: ClozeSpec): string[][] => spec.parts.flatMap((p) => (typeof p === "string" ? [] : [p.answers]));

/** Each gap's mark for the words given. */
export const clozeMarks = (spec: ClozeSpec, given: readonly string[]): Mark[] => clozeGaps(spec).map((answers, i) => mark(given[i] ?? "", answers));

/** The accepted answer to show against `given`: the one it was close to, if any. */
export const clozeShown = (answers: readonly string[], given: string): string => answers.find((a) => folded(a) === folded(given)) ?? answers[0]!;

/** What went back for a checked cloze: a person's summary, the score and each
 *  gap as it went. A gap right but for its accents counts as right. */
export function clozeResult(spec: ClozeSpec, given: readonly string[]): { summary: string; values: Record<string, string | number | string[]> } {
  const gaps = clozeGaps(spec);
  const marks = clozeMarks(spec, given);
  const total = gaps.length;
  const right = marks.filter((m) => m !== "wrong").length;
  const lines = gaps.map((answers, i) => {
    const g = (given[i] ?? "").trim() || "(blank)";
    const m = marks[i]!;
    if (m === "right") return `${g} ✓`;
    if (m === "close") return `${g} → ${clozeShown(answers, g)} (accents)`;
    return `${g} → ${answers[0]!}`;
  });
  const wrong = lines.filter((_, i) => marks[i] !== "right");
  const summary =
    `${KIND_LABEL.cloze}${spec.title ? ` (${spec.title})` : ""}: ${right} of ${total} right.` + (wrong.length ? ` ${wrong.join("; ")}.` : "");
  return { summary, values: { exercise: "cloze", right, total, gaps: lines } };
}

export function Cloze({ spec }: { spec: ClozeSpec }) {
  const { done, sending, canSend, failed, finish } = useFinish();
  const gaps = clozeGaps(spec);
  const [given, setGiven] = useState<string[]>(() => gaps.map(() => ""));
  const [checked, setChecked] = useState(false);
  const marks = checked ? clozeMarks(spec, given) : undefined;
  const started = given.some((g) => g.trim());
  const full = given.every((g) => g.trim());
  const inputs = useRef<(HTMLInputElement | null)[]>([]);

  const check = () => {
    if (checked || done || !full) return;
    setChecked(true);
    const { summary, values } = clozeResult(spec, given);
    void finish(summary, values);
  };

  /** Enter goes on to the next empty gap, and checks once every gap is filled. */
  const onKey = (i: number) => (e: KeyboardEvent) => {
    if (e.key !== "Enter") return;
    e.preventDefault();
    if (full) return check();
    const n = given.length;
    for (let k = 1; k <= n; k++) {
      const j = (i + k) % n;
      if (!given[j]?.trim()) return inputs.current[j]?.focus();
    }
  };

  if (done && !checked && !started) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-foot">This exercise was done already.</div>
      </LearnFrame>
    );
  }

  let gap = -1;
  const right = marks ? marks.filter((m) => m !== "wrong").length : 0;
  return (
    <LearnFrame spec={spec} extra={checked ? `${right} of ${gaps.length} right` : `${gaps.length} ${gaps.length === 1 ? "gap" : "gaps"}`}>
      <div className="wf-learn-cloze-text">
        {spec.parts.map((part, k) => {
          if (typeof part === "string") return <span key={k}>{part}</span>;
          const i = ++gap;
          const m = marks?.[i];
          const width = Math.max(3, ...part.answers.map((a) => a.length)) + 1;
          return (
            <span key={k} className="wf-learn-cloze-gap">
              <input
                className={`wf-learn-input wf-learn-cloze-input${m ? ` wf-learn-${m}` : ""}`}
                style={{ width: `${width + 2}ch` }}
                aria-label={`Gap ${i + 1}`}
                value={given[i] ?? ""}
                onChange={(e) => {
                  const next = given.slice();
                  next[i] = e.target.value;
                  setGiven(next);
                }}
                onKeyDown={onKey(i)}
                ref={(el) => {
                  inputs.current[i] = el;
                }}
                disabled={checked || done}
                autoComplete="off"
                autoCapitalize="off"
                spellCheck={false}
              />
              {m && (
                <span className={`wf-learn-cloze-mark wf-learn-cloze-${m}`} title={MARK_WORD[m]}>
                  {m === "right" ? "✓" : m === "close" ? `≈ ${clozeShown(part.answers, given[i] ?? "")}` : `✗ ${part.answers[0]}`}
                </span>
              )}
            </span>
          );
        })}
      </div>
      {checked && spec.translation && <div className="wf-learn-cloze-translation">{spec.translation}</div>}
      {checked && spec.explain && <div className="wf-learn-explain">{spec.explain}</div>}
      {!checked && !done && (
        <div className="wf-learn-row">
          <span className="wf-learn-grow" />
          <button type="button" className="wf-learn-btn wf-learn-primary" onClick={check} disabled={!full}>
            Check
          </button>
        </div>
      )}
      {checked && sending && <span className="wf-learn-note">Sending…</span>}
      {checked && failed && (
        <button
          type="button"
          className="wf-learn-btn wf-learn-primary"
          onClick={() => {
            const { summary, values } = clozeResult(spec, given);
            void finish(summary, values);
          }}
        >
          Send again
        </button>
      )}
      {(checked || done) && <FinishNote done={done} canSend={canSend} failed={failed} />}
    </LearnFrame>
  );
}
