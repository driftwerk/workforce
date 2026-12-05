// Answering a question in your own words, and a sentence of the learner's
// corrected. The answer goes back as it was written, for the teacher to read
// and reply to; a correction only shows what changed and why.

import { Fragment, useId, useState } from "react";

import type { CorrectionSpec, QaSpec } from "../learn";
import { plain } from "../learnText";
import { useHost, type RichHost } from "../host";
import { FinishNote, HearButton, LearnFrame, useFinish } from "./common";

/** What went back for an answered question: the answer, saying what it answers. */
export function qaResult(spec: QaSpec, answer: string): { summary: string; values: Record<string, string> } {
  const text = answer.trim();
  return {
    summary: `Answer to "${spec.question}": ${text}`,
    values: { exercise: "qa", question: spec.question, answer: text },
  };
}

/** Hearing the person once: what they said, or null when nothing was caught
 *  (they said nothing, or listening failed). */
export async function listenOnce(listen: RichHost["listen"], lang?: string): Promise<string | null> {
  if (!listen) return null;
  try {
    const heard = await listen(lang);
    const text = heard?.text.trim();
    return text ? text : null;
  } catch {
    return null;
  }
}

/** The English beside a sentence, behind a button so it isn't read first. */
export function Translation({ text }: { text?: string }) {
  const [open, setOpen] = useState(false);
  if (!text) return null;
  return (
    <div className="wf-learn-qa-translation">
      <button type="button" className="wf-learn-btn" aria-expanded={open} onClick={() => setOpen((o) => !o)}>
        {open ? "Hide the English" : "Show in English"}
      </button>
      {open && <div className="wf-learn-note">{text}</div>}
    </div>
  );
}

export function Qa({ spec }: { spec: QaSpec }) {
  const { latest, listening } = useHost();
  const { done, sending, canSend, failed, finish } = useFinish();
  const id = useId();
  const [answer, setAnswer] = useState("");
  // What was sent from here: set before sending, so an answer sent here shows
  // as sent rather than as answered before.
  const [sent, setSent] = useState<string | null>(null);
  const [hearing, setHearing] = useState(false);
  const [missed, setMissed] = useState(false);

  if (done && sent === null) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-qa-question">{spec.question}</div>
        <div className="wf-learn-foot">This question was answered already.</div>
      </LearnFrame>
    );
  }

  const send = () => {
    if (!answer.trim() || !canSend || sending || done) return;
    const { summary, values } = qaResult(spec, answer);
    setSent(answer.trim());
    void finish(summary, values);
  };

  const speakAnswer = async () => {
    if (hearing) return;
    setHearing(true);
    setMissed(false);
    const text = await listenOnce(latest.current?.listen, spec.lang);
    setHearing(false);
    if (text === null) setMissed(true);
    else setAnswer((was) => (was.trim() ? `${was.trimEnd()} ${text}` : text));
  };

  const locked = done || sending;
  return (
    <LearnFrame spec={spec}>
      <div className="wf-learn-qa-question">{spec.question}</div>
      <Translation text={spec.translation} />
      {done && sent !== null ? (
        <div className="wf-learn-qa-sent">
          <div className="wf-learn-kicker">Your answer</div>
          <div>{sent}</div>
        </div>
      ) : (
        <>
          <label className="wf-learn-qa-label" htmlFor={id}>
            Your answer
          </label>
          <textarea
            id={id}
            className="wf-learn-input wf-learn-qa-answer"
            rows={4}
            value={answer}
            placeholder={spec.placeholder}
            disabled={locked}
            onChange={(e) => setAnswer(e.target.value)}
          />
          <div className="wf-learn-row">
            {listening && (
              <button
                type="button"
                className={`wf-learn-btn${hearing ? " wf-learn-primary" : ""}`}
                onClick={() => (hearing ? latest.current?.stopListening?.() : void speakAnswer())}
                disabled={locked || (hearing && !latest.current?.stopListening)}
              >
                {hearing ? (latest.current?.stopListening ? "Stop, I've finished" : "Listening…") : "Speak your answer"}
              </button>
            )}
            {missed && (
              <span className="wf-learn-note" role="status">
                Didn't catch that. Try again.
              </span>
            )}
            <span className="wf-learn-grow" />
            {canSend && (
              <button type="button" className="wf-learn-btn wf-learn-primary" onClick={send} disabled={!answer.trim() || locked}>
                {sending ? "Sending…" : failed ? "Send again" : "Send"}
              </button>
            )}
          </div>
        </>
      )}
      <FinishNote done={done} canSend={canSend} failed={failed} />
    </LearnFrame>
  );
}

/** A word of a correction: kept, taken out, or put in. */
export interface DiffWord {
  op: "same" | "del" | "ins";
  word: string;
}

/** How `b` differs from `a`, word by word: the longest run of words they share
 *  (compared without case or punctuation) kept, the rest taken out of `a` or
 *  put in from `b`, a removal before what replaces it. A kept word is as `b`
 *  writes it; a token of punctuation alone is left out. */
export function wordDiff(a: string, b: string): DiffWord[] {
  const x = a.split(/\s+/).filter((w) => plain(w));
  const y = b.split(/\s+/).filter((w) => plain(w));
  const px = x.map(plain);
  const py = y.map(plain);
  const dp = Array.from({ length: x.length + 1 }, () => Array<number>(y.length + 1).fill(0));
  for (let i = x.length - 1; i >= 0; i--)
    for (let j = y.length - 1; j >= 0; j--) dp[i]![j] = px[i] === py[j] ? dp[i + 1]![j + 1]! + 1 : Math.max(dp[i + 1]![j]!, dp[i]![j + 1]!);
  const out: DiffWord[] = [];
  let i = 0;
  let j = 0;
  while (i < x.length && j < y.length) {
    if (px[i] === py[j]) {
      out.push({ op: "same", word: y[j]! });
      i++;
      j++;
    } else if (dp[i + 1]![j]! >= dp[i]![j + 1]!) {
      out.push({ op: "del", word: x[i]! });
      i++;
    } else {
      out.push({ op: "ins", word: y[j]! });
      j++;
    }
  }
  for (; i < x.length; i++) out.push({ op: "del", word: x[i]! });
  for (; j < y.length; j++) out.push({ op: "ins", word: y[j]! });
  return out;
}

export function Correction({ spec }: { spec: CorrectionSpec }) {
  const diff = wordDiff(spec.original, spec.corrected);
  return (
    <LearnFrame spec={spec}>
      <p className="wf-learn-correction-diff">
        {diff.map((d, i) => (
          <Fragment key={i}>
            {i > 0 && " "}
            {d.op === "same" ? (
              d.word
            ) : d.op === "del" ? (
              <del className="wf-learn-correction-del">
                <span className="wf-learn-correction-sr">removed: </span>
                {d.word}
              </del>
            ) : (
              <ins className="wf-learn-correction-ins">
                <span className="wf-learn-correction-sr">added: </span>
                {d.word}
              </ins>
            )}
          </Fragment>
        ))}
      </p>
      <div className="wf-learn-row">
        <span className="wf-learn-correction-full">{spec.corrected}</span>
        <span className="wf-learn-grow" />
        <HearButton text={spec.corrected} lang={spec.lang} />
      </div>
      {spec.notes && spec.notes.length > 0 && (
        <ul className="wf-learn-correction-notes">
          {spec.notes.map((n, i) => (
            <li key={i}>{n}</li>
          ))}
        </ul>
      )}
    </LearnFrame>
  );
}
