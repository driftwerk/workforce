// Flashcards: the front, flipped to the back, then rated by how well it was
// remembered. A card rated Again comes round once more before the end. The
// first rating of each card goes back, so the teacher can schedule its next
// review.

import { useState, type KeyboardEvent } from "react";

import type { CardsSpec } from "../learn";
import { FinishNote, HearButton, LearnFrame, useFinish } from "./common";

export type Rating = "again" | "hard" | "good" | "easy";

const RATINGS: { rating: Rating; label: string; key: string }[] = [
  { rating: "again", label: "Again", key: "1" },
  { rating: "hard", label: "Hard", key: "2" },
  { rating: "good", label: "Good", key: "3" },
  { rating: "easy", label: "Easy", key: "4" },
];

/** What went back for a finished deck: a person's summary and the fronts by rating. */
export function cardsResult(spec: CardsSpec, ratings: readonly Rating[]): { summary: string; values: Record<string, string | number | string[]> } {
  const by = (r: Rating) => spec.cards.filter((_, i) => ratings[i] === r).map((c) => c.front);
  const counts = RATINGS.map(({ rating }) => [rating, by(rating).length] as const).filter(([, n]) => n > 0);
  const again = by("again");
  const summary =
    `Flashcards${spec.title ? ` (${spec.title})` : ""}: ${spec.cards.length} reviewed, ` +
    counts.map(([r, n]) => `${n} ${r}`).join(", ") +
    "." +
    (again.length ? ` Again: ${again.join(", ")}.` : "");
  return {
    summary,
    values: { exercise: "cards", reviewed: spec.cards.length, again, hard: by("hard"), good: by("good"), easy: by("easy") },
  };
}

export function Cards({ spec }: { spec: CardsSpec }) {
  const { done, sending, canSend, failed, finish } = useFinish();
  // The cards still to show, by index: a card rated Again joins the end once.
  const [queue, setQueue] = useState<number[]>(() => spec.cards.map((_, i) => i));
  const [flipped, setFlipped] = useState(false);
  const [ratings, setRatings] = useState<(Rating | undefined)[]>(() => spec.cards.map(() => undefined));
  const [again, setAgain] = useState<Set<number>>(() => new Set());
  const current = queue[0];
  const finished = current === undefined;
  const seen = ratings.filter(Boolean).length;

  const rate = (rating: Rating) => {
    if (current === undefined || !flipped) return;
    const next = ratings.slice();
    next[current] ??= rating;
    setRatings(next);
    const rest = queue.slice(1);
    const comesBack = rating === "again" && !again.has(current);
    if (comesBack) setAgain(new Set(again).add(current));
    const after = comesBack ? [...rest, current] : rest;
    setQueue(after);
    setFlipped(false);
    if (!after.length) {
      const { summary, values } = cardsResult(spec, next as Rating[]);
      void finish(summary, values);
    }
  };

  const onKey = (e: KeyboardEvent) => {
    if (finished || e.target instanceof HTMLInputElement) return;
    if (e.key === " " && e.target === e.currentTarget) {
      e.preventDefault();
      setFlipped((f) => !f);
    }
    const r = RATINGS.find((x) => x.key === e.key);
    if (r && flipped) rate(r.rating);
  };

  if (done && !finished && seen === 0) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-foot">This deck was reviewed already.</div>
      </LearnFrame>
    );
  }

  const card = current === undefined ? undefined : spec.cards[current];
  return (
    <LearnFrame spec={spec} extra={finished ? `${spec.cards.length} reviewed` : `${Math.min(seen + 1, spec.cards.length)} / ${spec.cards.length}`}>
      <div className="wf-learn-bar" aria-hidden="true">
        <i style={{ width: `${(100 * seen) / spec.cards.length}%` }} />
      </div>
      {card ? (
        <div className="wf-learn-cards" tabIndex={0} onKeyDown={onKey}>
          <button type="button" className="wf-learn-card" onClick={() => setFlipped((f) => !f)} aria-label={flipped ? "Show the front" : "Show the back"}>
            {flipped ? (
              <>
                <span className="wf-learn-card-word">{card.back}</span>
                {card.example && <span className="wf-learn-card-example">{card.example}</span>}
                {card.example_translation && <span className="wf-learn-card-hint">{card.example_translation}</span>}
              </>
            ) : (
              <>
                <span className="wf-learn-card-word wf-learn-big">{card.front}</span>
                {card.hint && <span className="wf-learn-card-hint">{card.hint}</span>}
                <span className="wf-learn-card-tip">Click or press Space to turn it over</span>
              </>
            )}
          </button>
          <div className="wf-learn-row">
            <HearButton text={flipped && card.example ? card.example : card.front} lang={spec.lang} />
            <span className="wf-learn-grow" />
            {flipped &&
              RATINGS.map(({ rating, label, key }) => (
                <button key={rating} type="button" className={`wf-learn-btn wf-learn-rate-${rating}`} onClick={() => rate(rating)} title={`Press ${key}`}>
                  {label}
                </button>
              ))}
          </div>
        </div>
      ) : (
        <div className="wf-learn-done">
          {RATINGS.map(({ rating, label }) => {
            const n = ratings.filter((r) => r === rating).length;
            return n ? (
              <span key={rating} className={`wf-learn-chip wf-learn-rate-${rating}`}>
                {label} {n}
              </span>
            ) : null;
          })}
          {sending && <span className="wf-learn-note">Sending…</span>}
        </div>
      )}
      {finished && failed && (
        <button
          type="button"
          className="wf-learn-btn wf-learn-primary"
          onClick={() => {
            const { summary, values } = cardsResult(spec, ratings as Rating[]);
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
