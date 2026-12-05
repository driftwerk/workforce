// Put it in order: a sentence's words (or a word's letters) as shuffled tiles,
// tapped into a line to rebuild it. A tile in the line taps back out. Check
// once every tile is placed; the answer shows if it wasn't right, and the
// result goes back.

import { useMemo, useState } from "react";

import type { OrderSpec } from "../learn";
import { folded, plain, shuffled, type Mark } from "../learnText";
import { FinishNote, KIND_LABEL, LearnFrame, MARK_WORD, useFinish } from "./common";

/** The tiles an answer splits into: its words, or its letters without spaces. */
export const orderTiles = (spec: OrderSpec): string[] => (spec.by === "word" ? spec.answer.split(/\s+/).filter(Boolean) : [...spec.answer.replace(/\s+/g, "")]);

/** The tiles at `built` put together as the learner built them. */
export const orderGiven = (spec: OrderSpec, built: readonly number[]): string => {
  const tiles = orderTiles(spec);
  return built.map((i) => tiles[i] ?? "").join(spec.by === "word" ? " " : "");
};

/** How the line built compares with the answer. */
export function orderMark(spec: OrderSpec, given: string): Mark {
  const want = spec.by === "word" ? spec.answer : spec.answer.replace(/\s+/g, "");
  if (plain(given) === plain(want)) return "right";
  return folded(given) === folded(want) ? "close" : "wrong";
}

/** What went back for a checked line: a person's summary, whether it was
 *  right, the answer and what was built. */
export function orderResult(spec: OrderSpec, built: readonly number[]): { summary: string; values: Record<string, string | boolean> } {
  const given = orderGiven(spec, built);
  const m = orderMark(spec, given);
  const head = `${KIND_LABEL.order}${spec.title ? ` (${spec.title})` : ""}:`;
  const summary =
    m === "right"
      ? `${head} right, "${given}".`
      : m === "close"
        ? `${head} right but for the accents, "${given}" (answer "${spec.answer}").`
        : `${head} not right. Built "${given}", answer "${spec.answer}".`;
  return { summary, values: { exercise: "order", right: m !== "wrong", answer: spec.answer, given } };
}

export function Order({ spec }: { spec: OrderSpec }) {
  const { done, sending, canSend, failed, finish } = useFinish();
  const tiles = useMemo(() => orderTiles(spec), [spec]);
  const seed = `order:${spec.by}:${spec.answer}`;
  const bankOrder = useMemo(() => shuffledTiles(tiles, seed), [tiles, seed]);
  const [built, setBuilt] = useState<number[]>([]);
  const [checked, setChecked] = useState(false);
  const placed = new Set(built);
  const bank = bankOrder.filter((i) => !placed.has(i));
  const full = built.length === tiles.length;
  const given = orderGiven(spec, built);
  const m = checked ? orderMark(spec, given) : undefined;
  const show = (t: string) => (spec.by === "letter" ? t.toLocaleUpperCase() : t);

  const place = (i: number) => {
    if (checked || done) return;
    setBuilt([...built, i]);
  };
  const unplace = (i: number) => {
    if (checked || done) return;
    setBuilt(built.filter((b) => b !== i));
  };
  const check = () => {
    if (!full || checked || done) return;
    setChecked(true);
    const { summary, values } = orderResult(spec, built);
    void finish(summary, values);
  };

  if (done && !checked && built.length === 0) {
    return (
      <LearnFrame spec={spec}>
        {spec.prompt && <div className="wf-learn-order-prompt">{spec.prompt}</div>}
        <div className="wf-learn-foot">This exercise was done already.</div>
      </LearnFrame>
    );
  }

  return (
    <LearnFrame spec={spec} extra={checked ? (m ? MARK_WORD[m] : undefined) : `${built.length} of ${tiles.length} placed`}>
      {spec.prompt && <div className="wf-learn-order-prompt">{spec.prompt}</div>}
      <div
        className={`wf-learn-order-line${spec.by === "letter" ? " wf-learn-order-letters" : ""}${m ? ` wf-learn-${m}` : ""}`}
        role="group"
        aria-label="Your answer"
      >
        {built.length === 0 && <span className="wf-learn-order-empty">Tap the {spec.by === "word" ? "words" : "letters"} below in order</span>}
        {built.map((i, at) => (
          <button
            key={i}
            type="button"
            className="wf-learn-tile wf-learn-order-tile"
            onClick={() => unplace(i)}
            disabled={checked || done}
            aria-label={checked ? show(tiles[i]!) : `${show(tiles[i]!)}, place ${at + 1}: take it out`}
          >
            {show(tiles[i]!)}
          </button>
        ))}
      </div>
      {!checked && (
        <div className="wf-learn-order-bank" role="group" aria-label={spec.by === "word" ? "Words to use" : "Letters to use"}>
          {bank.map((i) => (
            <button key={i} type="button" className="wf-learn-tile wf-learn-order-tile" onClick={() => place(i)} disabled={done}>
              {show(tiles[i]!)}
            </button>
          ))}
        </div>
      )}
      {checked && m && (
        <div className={`wf-learn-order-verdict wf-learn-order-${m}`}>
          {m === "right" ? "✓ Right." : m === "close" ? `≈ Nearly: check the accents. ${spec.answer}` : `✗ Not quite. The answer: ${spec.answer}`}
        </div>
      )}
      {checked && spec.explain && <div className="wf-learn-explain">{spec.explain}</div>}
      {!checked && !done && (
        <div className="wf-learn-row">
          <button type="button" className="wf-learn-btn" onClick={() => setBuilt([])} disabled={built.length === 0}>
            Clear
          </button>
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
            const { summary, values } = orderResult(spec, built);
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

/** The tile indices shuffled by `seed`. With repeated tiles a shuffle can
 *  still read as the answer; it is turned round by one tile if so. */
function shuffledTiles(tiles: readonly string[], seed: string): number[] {
  const order = shuffled(
    tiles.map((_, i) => i),
    seed,
  );
  const reads = (o: number[]) => o.map((i) => tiles[i]).join("\u0000") === tiles.join("\u0000");
  for (let turn = 0; turn < order.length && reads(order); turn++) order.push(order.shift()!);
  return order;
}
