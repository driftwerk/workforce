// Listening and speaking: a sentence heard and typed out (dictation), and a
// sentence said aloud and heard back (speak). Both need the host's voice or
// microphone; without them each says so and shows the sentence instead.

import { useId, useRef, useState, type KeyboardEvent } from "react";

import type { DictationSpec, SpeakSpec } from "../learn";
import { markWords, score, type WordMark } from "../learnText";
import { useHost } from "../host";
import { FinishNote, HearButton, LearnFrame, MarkedWords, useFinish } from "./common";
import { listenOnce, Translation } from "./Qa";

/** How many times Speak may be tried before it sends its best. */
export const SPEAK_TRIES = 3;

/** The pause between words said one at a time. */
const WORD_PAUSE_MS = 350;

const plural = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`;

/** A word without the punctuation around it, for naming it in a summary. */
const bare = (w: string) => w.replace(/^[\p{P}]+|[\p{P}]+$/gu, "");

/** What went back for a dictation: the score, what was heard and for what,
 *  and how many accents and words were missed. */
export function dictationResult(spec: DictationSpec, given: string): { summary: string; values: Record<string, string | number> } {
  const text = given.trim();
  const { words } = markWords(spec.text, text);
  const s = score(words);
  const close = words.filter((w) => w.mark === "close").length;
  const wrong = words.filter((w) => w.mark === "wrong").length;
  const parts = [close ? `${plural(close, "accent", "accents")} missed` : "", wrong ? `${plural(wrong, "word", "words")} missed` : ""].filter(Boolean);
  return {
    summary: `Dictation: ${s}/100. Heard "${text}" for "${spec.text}"${parts.length ? ` (${parts.join(", ")})` : ""}.`,
    values: { exercise: "dictation", score: s, expected: spec.text, given: text },
  };
}

export function Dictation({ spec }: { spec: DictationSpec }) {
  const { latest, speech } = useHost();
  const { done, sending, canSend, failed, finish } = useFinish();
  const id = useId();
  const [given, setGiven] = useState("");
  const [checked, setChecked] = useState<{ words: WordMark[]; extra: string[]; score: number } | null>(null);
  const [playing, setPlaying] = useState(false);
  const [problem, setProblem] = useState(false);

  if (!speech) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-foot">Audio isn't available here, so here is the sentence to read instead.</div>
        <div className="wf-learn-dict-text">{spec.text}</div>
        {spec.translation && <div className="wf-learn-note">{spec.translation}</div>}
        {spec.explain && <div className="wf-learn-explain">{spec.explain}</div>}
      </LearnFrame>
    );
  }

  if (done && !checked) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-foot">This dictation was done already.</div>
      </LearnFrame>
    );
  }

  /** Say each of `parts` in turn, pausing between them. */
  const play = async (parts: string[]) => {
    const speak = latest.current?.speak;
    if (!speak || playing) return;
    setPlaying(true);
    setProblem(false);
    try {
      for (let i = 0; i < parts.length; i++) {
        if (i > 0) await new Promise((r) => setTimeout(r, WORD_PAUSE_MS));
        await speak(parts[i]!, spec.lang);
      }
    } catch {
      setProblem(true);
    } finally {
      setPlaying(false);
    }
  };

  const send = () => {
    const { summary, values } = dictationResult(spec, given);
    void finish(summary, values);
  };

  const check = () => {
    if (checked || !given.trim()) return;
    const { words, extra } = markWords(spec.text, given);
    setChecked({ words, extra, score: score(words) });
    send();
  };

  const onKey = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Enter") {
      e.preventDefault();
      check();
    }
  };

  return (
    <LearnFrame spec={spec} extra={checked ? `${checked.score}/100` : undefined}>
      <div className="wf-learn-row">
        <button type="button" className="wf-learn-btn wf-learn-primary wf-learn-dict-play" onClick={() => void play([spec.text])} disabled={playing}>
          <svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
            <path d="M8 5v14l11-7z" />
          </svg>
          {playing ? "Playing…" : "Play"}
        </button>
        <button type="button" className="wf-learn-btn" onClick={() => void play(spec.text.split(/\s+/).filter(Boolean))} disabled={playing}>
          Word by word
        </button>
        {problem && (
          <span className="wf-learn-note" role="status">
            Couldn't play that. Try again.
          </span>
        )}
      </div>
      <label className="wf-learn-dict-label" htmlFor={id}>
        What did you hear?
      </label>
      <div className="wf-learn-row">
        <input
          id={id}
          className="wf-learn-input wf-learn-grow"
          value={given}
          disabled={!!checked}
          autoComplete="off"
          spellCheck={false}
          onChange={(e) => setGiven(e.target.value)}
          onKeyDown={onKey}
        />
        {!checked && (
          <button type="button" className="wf-learn-btn wf-learn-primary" onClick={check} disabled={!given.trim()}>
            Check
          </button>
        )}
      </div>
      {checked && (
        <div className="wf-learn-dict-result">
          <div>
            <MarkedWords words={checked.words} />
          </div>
          <div className="wf-learn-dict-score">
            <b>{checked.score}/100</b>
            {checked.extra.length > 0 && <span className="wf-learn-note"> Not in the sentence: {checked.extra.join(" ")}</span>}
          </div>
          {spec.translation && <div className="wf-learn-note">{spec.translation}</div>}
          {spec.explain && <div className="wf-learn-explain">{spec.explain}</div>}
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

/** What went back for a spoken sentence: its best try (the first of the
 *  highest scores), out of how many, and the words that try missed. */
export function speakResult(spec: SpeakSpec, heard: readonly string[]): { summary: string; values: Record<string, string | number> } {
  const marked = heard.map((h) => markWords(spec.text, h).words);
  let best = 0;
  marked.forEach((w, i) => {
    if (score(w) > score(marked[best] ?? [])) best = i;
  });
  const words = marked[best] ?? [];
  const s = score(words);
  const missed = words.filter((w) => w.mark === "wrong").map((w) => bare(w.word));
  const accents = words.filter((w) => w.mark === "close").map((w) => bare(w.word));
  const quoted = /[.!?…]$/.test(spec.text) ? `"${spec.text}"` : `"${spec.text}".`;
  const summary =
    `Said ${quoted} ` +
    (heard.length === 1 ? `One try: ${s}/100.` : `Best of ${heard.length} tries: ${s}/100.`) +
    (missed.length ? ` Missed: ${missed.join(", ")}.` : "") +
    (accents.length ? ` Accents: ${accents.join(", ")}.` : "");
  return {
    summary,
    values: { exercise: "speak", score: s, tries: heard.length, expected: spec.text, heard: heard[best] ?? "" },
  };
}

export function Speak({ spec }: { spec: SpeakSpec }) {
  const { latest, listening } = useHost();
  const { done, sending, canSend, failed, finish } = useFinish();
  const [tries, setTries] = useState<string[]>([]);
  const [hearing, setHearing] = useState(false);
  const [missed, setMissed] = useState(false);
  const [finished, setFinished] = useState(false);
  // Sending happens from one place once; this guards a Done click landing in
  // the same tick as the last try's own send.
  const sentOnce = useRef(false);

  if (!listening) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-speak-text">{spec.text}</div>
        {spec.translation && <div className="wf-learn-note">{spec.translation}</div>}
        <div className="wf-learn-foot">
          Speaking practice needs the microphone, which isn't available here. Say it aloud to yourself, or say it to your teacher in a voice chat.
        </div>
        <div className="wf-learn-row">
          <HearButton text={spec.text} lang={spec.lang} />
        </div>
      </LearnFrame>
    );
  }

  if (done && tries.length === 0) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-speak-text">{spec.text}</div>
        <div className="wf-learn-foot">This was practised already.</div>
      </LearnFrame>
    );
  }

  const send = (all: readonly string[]) => {
    const { summary, values } = speakResult(spec, all);
    void finish(summary, values);
  };

  const complete = (all: readonly string[]) => {
    if (sentOnce.current || !all.length) return;
    sentOnce.current = true;
    setFinished(true);
    send(all);
  };

  const record = async () => {
    if (hearing || finished || tries.length >= SPEAK_TRIES) return;
    setHearing(true);
    setMissed(false);
    const text = await listenOnce(latest.current?.listen, spec.lang);
    setHearing(false);
    if (text === null) {
      setMissed(true);
      return;
    }
    const next = [...tries, text];
    setTries(next);
    if (next.length >= SPEAK_TRIES) complete(next);
  };

  const last = tries.length ? markWords(spec.text, tries[tries.length - 1]!) : null;
  const lastScore = last ? score(last.words) : 0;
  const best = tries.length ? Math.max(...tries.map((t) => score(markWords(spec.text, t).words))) : 0;
  return (
    <LearnFrame spec={spec} extra={tries.length ? `Try ${tries.length} of ${SPEAK_TRIES}` : undefined}>
      <div className="wf-learn-speak-text">{spec.text}</div>
      <Translation text={spec.translation} />
      <div className="wf-learn-row">
        <HearButton text={spec.text} lang={spec.lang} />
        {!finished && (
          <button
            type="button"
            className="wf-learn-btn wf-learn-primary wf-learn-speak-mic"
            onClick={() => (hearing ? latest.current?.stopListening?.() : void record())}
            disabled={hearing && !latest.current?.stopListening}
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
              <rect x="9" y="3" width="6" height="11" rx="3" />
              <path d="M5 11a7 7 0 0 0 14 0M12 18v3" />
            </svg>
            {hearing ? (latest.current?.stopListening ? "Stop, I've finished" : "Listening…") : tries.length ? "Try again" : "Speak"}
          </button>
        )}
        <span className="wf-learn-grow" />
        {!finished && tries.length > 0 && (
          <button type="button" className="wf-learn-btn" onClick={() => complete(tries)} disabled={hearing}>
            Done
          </button>
        )}
      </div>
      {missed && (
        <div className="wf-learn-note" role="status">
          Didn't catch that. Try again.
        </div>
      )}
      {last && (
        <div className="wf-learn-speak-result" aria-live="polite">
          <div>
            <MarkedWords words={last.words} />
          </div>
          <div className="wf-learn-speak-score">
            <b>{lastScore}/100</b>
            {tries.length > 1 && <span className="wf-learn-note"> Best so far: {best}/100</span>}
          </div>
          <div className="wf-learn-note">Heard: "{tries[tries.length - 1]}"</div>
          {last.extra.length > 0 && <div className="wf-learn-note">Not in the sentence: {last.extra.join(" ")}</div>}
          {spec.tip && <div className="wf-learn-explain">{spec.tip}</div>}
        </div>
      )}
      {finished && failed && (
        <button type="button" className="wf-learn-btn wf-learn-primary" onClick={() => send(tries)} disabled={sending}>
          Send again
        </button>
      )}
      {finished && sending && <div className="wf-learn-note">Sending…</div>}
      {finished && <FinishNote done={done} canSend={canSend} failed={failed} />}
    </LearnFrame>
  );
}
