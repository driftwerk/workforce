// Conjugating a verb: its forms by person in one tense, some given, the rest
// written in. Checked all at once; an accent slip counts as right but shows
// the spelling, a wrong or blank form shows the right one.

import { useId, useRef, useState, type KeyboardEvent } from "react";

import type { ConjugateSpec } from "../learn";
import { mark, type Mark } from "../learnText";
import { FinishNote, LearnFrame, MARK_WORD, useFinish } from "./common";

/** What went back for a checked table. `answers` lines up with `spec.forms`;
 *  only the forms not shown are counted. An accent slip counts as right. */
export function conjugateResult(
  spec: ConjugateSpec,
  answers: readonly string[],
): { summary: string; values: Record<string, string | number | string[]> } {
  const asked = spec.forms.map((f, i) => ({ ...f, given: (answers[i] ?? "").trim() })).filter((f) => !f.shown);
  const marked = asked.map((f) => ({ ...f, mark: mark(f.given, [f.form]) }));
  const wrong = marked.filter((f) => f.mark === "wrong");
  const close = marked.filter((f) => f.mark === "close");
  const right = marked.length - wrong.length;
  const summary =
    `Conjugation of ${spec.verb} (${spec.tense}): ${right} of ${marked.length} right.` +
    wrong.map((f) => ` ${f.person}: ${f.given ? `wrote "${f.given}"` : "left blank"}, right "${f.form}".`).join("") +
    close.map((f) => ` ${f.person}: accents, wrote "${f.given}" for "${f.form}".`).join("");
  return {
    summary,
    values: {
      exercise: "conjugate",
      verb: spec.verb,
      tense: spec.tense,
      right,
      total: marked.length,
      wrong: wrong.map((f) => `${f.person}: ${f.given || "(blank)"} → ${f.form}`),
    },
  };
}

export function Conjugate({ spec }: { spec: ConjugateSpec }) {
  const { done, sending, canSend, failed, finish } = useFinish();
  const id = useId();
  const [answers, setAnswers] = useState<string[]>(() => spec.forms.map(() => ""));
  const [marks, setMarks] = useState<(Mark | undefined)[] | null>(null);
  const inputs = useRef<(HTMLInputElement | null)[]>([]);
  const askedIdx = spec.forms.flatMap((f, i) => (f.shown ? [] : [i]));
  const checked = marks !== null;

  if (done && !checked) {
    return (
      <LearnFrame spec={spec} label={`${spec.verb} · ${spec.tense}`}>
        <div className="wf-learn-foot">This was done already.</div>
      </LearnFrame>
    );
  }

  const send = () => {
    const { summary, values } = conjugateResult(spec, answers);
    void finish(summary, values);
  };

  const check = () => {
    if (checked) return;
    setMarks(spec.forms.map((f, i) => (f.shown ? undefined : mark(answers[i] ?? "", [f.form]))));
    send();
  };

  const onKey = (e: KeyboardEvent<HTMLInputElement>, i: number) => {
    if (e.key !== "Enter") return;
    e.preventDefault();
    const at = askedIdx.indexOf(i);
    const next = askedIdx[at + 1];
    if (next === undefined) check();
    else inputs.current[next]?.focus();
  };

  const right = marks ? askedIdx.filter((i) => marks[i] !== "wrong").length : 0;
  return (
    <LearnFrame spec={spec} label={`${spec.verb} · ${spec.tense}`} extra={checked ? `${right} / ${askedIdx.length} right` : undefined}>
      <div className="wf-learn-conj-grid">
        {spec.forms.map((f, i) => {
          const m = marks?.[i];
          return (
            <div key={i} className="wf-learn-conj-row">
              {f.shown ? (
                <span className="wf-learn-conj-person">{f.person}</span>
              ) : (
                <label className="wf-learn-conj-person" htmlFor={`${id}-${i}`}>
                  {f.person}
                </label>
              )}
              {f.shown ? (
                <span className="wf-learn-conj-shown">{f.form}</span>
              ) : (
                <span className="wf-learn-conj-cell">
                  <input
                    id={`${id}-${i}`}
                    ref={(el) => {
                      inputs.current[i] = el;
                    }}
                    className={`wf-learn-input wf-learn-conj-input${m ? ` wf-learn-${m}` : ""}`}
                    value={answers[i] ?? ""}
                    disabled={checked}
                    autoComplete="off"
                    autoCapitalize="off"
                    spellCheck={false}
                    onChange={(e) => {
                      const next = answers.slice();
                      next[i] = e.target.value;
                      setAnswers(next);
                    }}
                    onKeyDown={(e) => onKey(e, i)}
                  />
                  {m && (
                    <span className={`wf-learn-conj-mark wf-learn-conj-mark-${m}`}>
                      {m === "right" ? "✓ right" : m === "close" ? `~ ${MARK_WORD.close}: ${f.form}` : `✗ ${f.form}`}
                    </span>
                  )}
                </span>
              )}
            </div>
          );
        })}
      </div>
      {checked && spec.explain && <div className="wf-learn-explain">{spec.explain}</div>}
      {!checked && askedIdx.length > 0 && (
        <div className="wf-learn-row">
          <span className="wf-learn-grow" />
          <button type="button" className="wf-learn-btn wf-learn-primary" onClick={check}>
            Check
          </button>
        </div>
      )}
      {checked && failed && (
        <button type="button" className="wf-learn-btn wf-learn-primary" onClick={send} disabled={sending}>
          Send again
        </button>
      )}
      {checked && sending && <div className="wf-learn-note">Sending…</div>}
      {checked && <FinishNote done={done} canSend={canSend} failed={failed} />}
    </LearnFrame>
  );
}
