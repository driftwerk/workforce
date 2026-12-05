// What every wf-learn exercise shares: its frame, handing the result back to
// the conversation once, and hearing a word said.

import { useState, type ReactNode } from "react";

import { useHost } from "../host";
import type { SubmitValue } from "../spec";
import type { LearnKind, LearnSpec } from "../learn";
import { markWords, type Mark, type WordMark } from "../learnText";

/** What each kind is called above its block. */
export const KIND_LABEL: Record<LearnKind, string> = {
  cards: "Flashcards",
  quiz: "Quiz",
  cloze: "Fill the gap",
  match: "Match the pairs",
  order: "Put it in order",
  qa: "Answer in your own words",
  correction: "Corrected",
  conjugate: "Conjugate",
  dictation: "Listen and type",
  speak: "Say it aloud",
  video: "Watch",
  crossword: "Crossword",
  plan: "Today's plan",
  progress: "Your progress",
};

/** An exercise's frame: what kind it is, its title and note, then itself. */
export function LearnFrame({
  spec,
  label,
  extra,
  children,
}: {
  spec: LearnSpec;
  /** In place of the kind's own label. */
  label?: string;
  /** Beside the label, at the far end: a count, a timer. */
  extra?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className={`wf-learn wf-learn-${spec.kind}`} aria-label={spec.title ?? label ?? KIND_LABEL[spec.kind]}>
      <div className="wf-learn-head">
        <span className="wf-learn-kicker">{label ?? KIND_LABEL[spec.kind]}</span>
        {extra && <span className="wf-learn-extra">{extra}</span>}
      </div>
      {spec.title && <div className="wf-learn-title">{spec.title}</div>}
      {spec.note && <div className="wf-learn-note">{spec.note}</div>}
      {children}
    </section>
  );
}

/** Handing an exercise's result back, once. `done` is true once it went (or
 *  the message was answered already); `canSend` is false when the host takes
 *  no answers, and the exercise is then for practice only. */
export function useFinish(): {
  done: boolean;
  sending: boolean;
  canSend: boolean;
  failed: boolean;
  finish: (summary: string, values: Record<string, SubmitValue>) => Promise<void>;
} {
  const { latest, forms, answered } = useHost();
  const [sent, setSent] = useState(false);
  const [sending, setSending] = useState(false);
  const [failed, setFailed] = useState(false);
  const finish = async (summary: string, values: Record<string, SubmitValue>) => {
    const submit = latest.current?.submitForm;
    if (sent || answered || sending || !submit) return;
    setSending(true);
    setFailed(false);
    try {
      const delivered = await submit(summary, values);
      setSent(delivered);
      setFailed(!delivered);
    } catch {
      setFailed(true);
    } finally {
      setSending(false);
    }
  };
  return { done: sent || answered, sending, canSend: forms, failed, finish };
}

/** The line at an exercise's foot once it's finished. */
export function FinishNote({ done, canSend, failed }: { done: boolean; canSend: boolean; failed: boolean }) {
  if (failed) return <div className="wf-learn-foot wf-learn-bad">Your answers didn't send. Try again.</div>;
  if (done) return <div className="wf-learn-foot">Sent. Your teacher sees how it went.</div>;
  if (!canSend) return <div className="wf-learn-foot">For practice: answers aren't sent from here.</div>;
  return null;
}

/** "Hear it": `text` said aloud in `lang`, when the host can speak. */
export function HearButton({ text, lang, label = "Hear it" }: { text: string; lang?: string; label?: string }) {
  const { latest, speech } = useHost();
  const [saying, setSaying] = useState(false);
  const [problem, setProblem] = useState(false);
  if (!speech) return null;
  const hear = async () => {
    const speak = latest.current?.speak;
    if (!speak || saying) return;
    setSaying(true);
    setProblem(false);
    try {
      await speak(text, lang);
    } catch {
      setProblem(true);
    } finally {
      setSaying(false);
    }
  };
  return (
    <button type="button" className="wf-learn-btn" onClick={hear} disabled={saying} title={problem ? "Couldn't play that. Try again." : undefined}>
      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
        <path d="M11 5 6 9H3v6h3l5 4zM15.5 8.5a5 5 0 0 1 0 7" />
      </svg>
      {saying ? "Playing…" : problem ? "Try again" : label}
    </button>
  );
}

/** How a mark reads to someone who can't see its colour. */
export const MARK_WORD: Record<Mark, string> = { right: "right", close: "check the accents", wrong: "not right" };

/** The expected words, each marked by whether the answer had it. */
export function MarkedWords({ words }: { words: readonly WordMark[] }) {
  return (
    <span className="wf-learn-marked">
      {words.map((w, i) => (
        <span key={i}>
          {i > 0 && " "}
          <span className={`wf-learn-mark wf-learn-mark-${w.mark}`} title={MARK_WORD[w.mark]}>
            {w.word}
          </span>
        </span>
      ))}
    </span>
  );
}

export { markWords };
