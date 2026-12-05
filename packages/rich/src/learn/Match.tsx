// Match the pairs: two shuffled columns, a word on each side picked in either
// order. A pair that belongs together is marked and set aside; one that
// doesn't flashes and counts as a mistake. The result goes back once every
// pair is matched.

import { useEffect, useMemo, useRef, useState } from "react";

import type { MatchSpec } from "../learn";
import { shuffled } from "../learnText";
import { FinishNote, KIND_LABEL, LearnFrame, useFinish } from "./common";

/** How long a wrong pair shows as wrong, in milliseconds. */
const FLASH_MS = 700;

/** What went back for a matched set: a person's summary, the mistakes, and the
 *  left-hand words that were mixed up (each once). */
export function matchResult(spec: MatchSpec, mistakes: number, mixedUp: readonly string[]): { summary: string; values: Record<string, string | number | string[]> } {
  const mixed = [...new Set(mixedUp)];
  const pairs = spec.pairs.length;
  const summary =
    `${KIND_LABEL.match}${spec.title ? ` (${spec.title})` : ""}: ${pairs} pairs matched with ${mistakes === 0 ? "no mistakes" : mistakes === 1 ? "1 mistake" : `${mistakes} mistakes`}.` +
    (mixed.length ? ` Mixed up: ${mixed.join(", ")}.` : "");
  return { summary, values: { exercise: "match", pairs, mistakes, mixed_up: mixed } };
}

type Side = "left" | "right";

export function Match({ spec }: { spec: MatchSpec }) {
  const { done, sending, canSend, failed, finish } = useFinish();
  const key = JSON.stringify(spec.pairs);
  // Each column holds pair indices, shuffled on its own seed.
  const left = useMemo(() => shuffled(spec.pairs.map((_, i) => i), `match:L:${key}`), [key, spec.pairs]);
  const right = useMemo(() => shuffled(spec.pairs.map((_, i) => i), `match:R:${key}`), [key, spec.pairs]);
  const [matched, setMatched] = useState<Set<number>>(() => new Set());
  const [picked, setPicked] = useState<{ left?: number; right?: number }>({});
  const [flash, setFlash] = useState<{ left: number; right: number } | undefined>();
  const [mistakes, setMistakes] = useState(0);
  const [mixedUp, setMixedUp] = useState<string[]>([]);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);

  const total = spec.pairs.length;
  const finished = matched.size === total;

  const choose = (side: Side, pair: number) => {
    if (finished || matched.has(pair)) return;
    const next = { ...picked, [side]: picked[side] === pair ? undefined : pair };
    if (next.left === undefined || next.right === undefined) {
      setPicked(next);
      return;
    }
    setPicked({});
    if (next.left === next.right) {
      const now = new Set(matched).add(pair);
      setMatched(now);
      if (now.size === total) {
        const { summary, values } = matchResult(spec, mistakes, mixedUp);
        void finish(summary, values);
      }
      return;
    }
    const more = [...mixedUp, spec.pairs[next.left]![0]];
    setMistakes(mistakes + 1);
    setMixedUp(more);
    clearTimeout(timer.current);
    setFlash({ left: next.left, right: next.right });
    timer.current = setTimeout(() => setFlash(undefined), FLASH_MS);
  };

  if (done && !finished && matched.size === 0 && mistakes === 0) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-foot">These pairs were matched already.</div>
      </LearnFrame>
    );
  }

  const column = (side: Side, order: number[]) => (
    <div className="wf-learn-match-col" role="group" aria-label={side === "left" ? "Words" : "Their matches"}>
      {order.map((pair) => {
        const word = spec.pairs[pair]![side === "left" ? 0 : 1];
        const isMatched = matched.has(pair);
        const isPicked = picked[side] === pair;
        const isWrong = flash?.[side] === pair;
        const state = isMatched ? " wf-learn-right wf-learn-match-done" : isWrong ? " wf-learn-wrong" : isPicked ? " wf-learn-picked" : "";
        return (
          <button
            key={pair}
            type="button"
            className={`wf-learn-tile wf-learn-match-tile${state}`}
            onClick={() => choose(side, pair)}
            disabled={isMatched || finished}
            aria-pressed={isMatched ? undefined : isPicked}
          >
            <span className="wf-learn-match-word">{word}</span>
            {isMatched && <span className="wf-learn-match-sign"> ✓ matched</span>}
            {isWrong && <span className="wf-learn-match-sign"> ✗ not a pair</span>}
          </button>
        );
      })}
    </div>
  );

  return (
    <LearnFrame
      spec={spec}
      extra={`${matched.size} of ${total} matched · ${mistakes === 1 ? "1 mistake" : `${mistakes} mistakes`}`}
    >
      <div className="wf-learn-match">
        {column("left", left)}
        {column("right", right)}
      </div>
      {finished && (
        <div className="wf-learn-done">
          <span className="wf-learn-chip">All {total} matched</span>
          <span className="wf-learn-chip">{mistakes === 0 ? "No mistakes" : mistakes === 1 ? "1 mistake" : `${mistakes} mistakes`}</span>
          {sending && <span className="wf-learn-note">Sending…</span>}
        </div>
      )}
      {finished && failed && (
        <button
          type="button"
          className="wf-learn-btn wf-learn-primary"
          onClick={() => {
            const { summary, values } = matchResult(spec, mistakes, mixedUp);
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
