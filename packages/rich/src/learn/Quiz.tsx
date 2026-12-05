// A quiz: one question at a time, each answered by picking one of its
// options. The pick is marked at once, with the right one shown and why, then
// Next. Odd-one-out questions are quizzes too. The score goes back at the end.

import { useRef, useState, type KeyboardEvent } from "react";

import type { QuizSpec } from "../learn";
import { FinishNote, KIND_LABEL, LearnFrame, useFinish } from "./common";

/** What went back for a finished quiz: a person's summary, the score and
 *  each question missed. `picks` holds the option picked for each question. */
export function quizResult(spec: QuizSpec, picks: readonly (number | undefined)[]): { summary: string; values: Record<string, string | number | string[]> } {
  const total = spec.questions.length;
  const missed = spec.questions.flatMap((q, i) => {
    const p = picks[i];
    if (p === q.answer) return [];
    return [{ prompt: q.prompt, picked: p === undefined ? "nothing" : (q.options[p] ?? "nothing"), right: q.options[q.answer]! }];
  });
  const right = total - missed.length;
  const summary =
    `${KIND_LABEL.quiz}${spec.title ? ` (${spec.title})` : ""}: ${right} of ${total} right.` +
    (missed.length ? ` Missed: ${missed.map((m) => `"${m.prompt}" (picked "${m.picked}", right "${m.right}")`).join("; ")}.` : "");
  return {
    summary,
    values: { exercise: "quiz", right, total, missed: missed.map((m) => `${m.prompt} → ${m.picked} (right: ${m.right})`) },
  };
}

export function Quiz({ spec }: { spec: QuizSpec }) {
  const { done, sending, canSend, failed, finish } = useFinish();
  const body = useRef<HTMLDivElement>(null);
  const [at, setAt] = useState(0);
  const [picks, setPicks] = useState<(number | undefined)[]>([]);
  const total = spec.questions.length;
  const finished = at >= total;
  const question = finished ? undefined : spec.questions[at];
  const picked = picks[at];
  const answered = picked !== undefined;
  const right = picks.filter((p, i) => p !== undefined && p === spec.questions[i]?.answer).length;
  const started = picks.some((p) => p !== undefined);

  const pick = (option: number) => {
    if (!question || answered || option < 0 || option >= question.options.length) return;
    // The options go disabled: keep focus in the block so its keys still work.
    if (body.current?.contains(document.activeElement)) body.current.focus();
    const next = picks.slice();
    next[at] = option;
    setPicks(next);
  };

  const next = () => {
    if (!answered) return;
    // Keep the keys working: the Next button goes, so focus goes back to the block.
    if (body.current?.contains(document.activeElement)) body.current.focus();
    setAt(at + 1);
    if (at + 1 >= total) {
      const { summary, values } = quizResult(spec, picks);
      void finish(summary, values);
    }
  };

  const onKey = (e: KeyboardEvent) => {
    if (finished || e.altKey || e.ctrlKey || e.metaKey) return;
    if (/^[1-9]$/.test(e.key) && !answered) {
      e.preventDefault();
      pick(Number(e.key) - 1);
    } else if (e.key === "Enter" && answered && e.target === e.currentTarget) {
      e.preventDefault();
      next();
    }
  };

  if (done && !finished && !started) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-foot">This quiz was answered already.</div>
      </LearnFrame>
    );
  }

  const progress = picks.filter((p) => p !== undefined).length;
  return (
    <LearnFrame spec={spec} extra={finished ? `${right} of ${total} right` : `${at + 1} of ${total} · ${right} right`}>
      <div className="wf-learn-bar" aria-hidden="true">
        <i style={{ width: `${(100 * progress) / total}%` }} />
      </div>
      {question ? (
        <div
          ref={body}
          className="wf-learn-quiz-body"
          tabIndex={0}
          onKeyDown={onKey}
          aria-label={`Question ${at + 1} of ${total}. Press 1 to ${question.options.length} to pick an answer.`}
        >
          <div className="wf-learn-quiz-prompt">{question.prompt}</div>
          <div className="wf-learn-quiz-options">
            {question.options.map((option, i) => {
              const isRight = answered && i === question.answer;
              const isWrongPick = answered && i === picked && i !== question.answer;
              return (
                <button
                  key={i}
                  type="button"
                  className={`wf-learn-tile wf-learn-quiz-option${isRight ? " wf-learn-right" : ""}${isWrongPick ? " wf-learn-wrong" : ""}`}
                  onClick={() => pick(i)}
                  disabled={answered}
                  title={answered ? undefined : `Press ${i + 1}`}
                >
                  <span className="wf-learn-quiz-key" aria-hidden="true">
                    {i + 1}
                  </span>
                  <span className="wf-learn-quiz-text">{option}</span>
                  {isRight && <span className="wf-learn-quiz-verdict">✓ correct</span>}
                  {isWrongPick && <span className="wf-learn-quiz-verdict">✗ your answer</span>}
                </button>
              );
            })}
          </div>
          {answered && question.explain && <div className="wf-learn-explain">{question.explain}</div>}
          {answered && (
            <div className="wf-learn-row">
              <span className="wf-learn-grow" />
              <button type="button" className="wf-learn-btn wf-learn-primary" onClick={next}>
                {at + 1 >= total ? "See your score" : "Next"}
              </button>
            </div>
          )}
        </div>
      ) : (
        <div className="wf-learn-done">
          <span className="wf-learn-quiz-score">
            {right} of {total} right
          </span>
          {sending && <span className="wf-learn-note">Sending…</span>}
        </div>
      )}
      {finished && failed && (
        <button
          type="button"
          className="wf-learn-btn wf-learn-primary"
          onClick={() => {
            const { summary, values } = quizResult(spec, picks);
            void finish(summary, values);
          }}
        >
          Send again
        </button>
      )}
      {(finished || done) && <FinishNote done={done} canSend={canSend} failed={failed} />}
    </LearnFrame>
  );
}
