// A video to watch: one elsewhere, opened in the browser, or a file in the
// conversation played here with its subtitles drawn by the block itself, so
// each word can be tapped to ask about later. Watching it through, or saying
// so, sends back the words the learner picked out.

import { useEffect, useMemo, useRef, useState } from "react";

import { useHost } from "../host";
import type { VideoSpec } from "../learn";
import { FinishNote, LearnFrame, useFinish } from "./common";

/** One subtitle: when it shows, in seconds, and its lines (the language
 *  learnt first, then the translation). */
export interface Cue {
  start: number;
  end: number;
  lines: string[];
}

const TIME = /^(?:(\d+):)?(\d{1,2}):(\d{2})[.,](\d{1,3})$/;

/** A WebVTT timestamp (`01:02:03.456` or `02:03.456`) in seconds, or null. */
function seconds(stamp: string): number | null {
  const m = TIME.exec(stamp.trim());
  if (!m) return null;
  return Number(m[1] ?? 0) * 3600 + Number(m[2]) * 60 + Number(m[3]) + Number(m[4]!.padEnd(3, "0")) / 1000;
}

const ENTITIES: Record<string, string> = { "&amp;": "&", "&lt;": "<", "&gt;": ">", "&nbsp;": " ", "&quot;": '"', "&#39;": "'" };

/** A cue line as plain text: tags (`<i>`, `<c.x>`, `<v Name>`, inline
 *  timestamps) gone, the common entities decoded. */
const cueText = (line: string): string =>
  line
    .replace(/<[^>]*>/g, "")
    .replace(/&(amp|lt|gt|nbsp|quot|#39);/g, (e) => ENTITIES[e] ?? e)
    .replace(/\s+/g, " ")
    .trim();

/** The cues of a WebVTT file, in the order written. Header, NOTE, STYLE and
 *  REGION blocks, cue ids and cue settings are skipped; a block without a
 *  readable timing line is dropped. */
export function parseVtt(text: string): Cue[] {
  const blocks = text
    .replace(/^﻿/, "")
    .replace(/\r\n?/g, "\n")
    .split(/\n[ \t]*\n/);
  const cues: Cue[] = [];
  for (const block of blocks) {
    const lines = block.split("\n");
    while (lines.length && !lines[0]!.trim()) lines.shift();
    const first = lines[0]?.trim() ?? "";
    if (!first || /^(WEBVTT|NOTE|STYLE|REGION)(\s|$)/.test(first)) continue;
    // The timing line comes first, or second after a cue id.
    const at = lines.findIndex((l) => l.includes("-->"));
    if (at < 0 || at > 1) continue;
    const [from, rest] = lines[at]!.split("-->");
    const start = seconds(from ?? "");
    const end = seconds((rest ?? "").trim().split(/\s+/)[0] ?? "");
    if (start === null || end === null) continue;
    const said = lines
      .slice(at + 1)
      .map(cueText)
      .filter(Boolean);
    if (said.length) cues.push({ start, end, lines: said });
  }
  return cues;
}

/** A tapped word without the punctuation at its ends (`vê,` is `vê`; `d'água` stays). */
export const bareWord = (word: string): string => word.replace(/^[\p{P}\p{S}]+|[\p{P}\p{S}]+$/gu, "");

/** What went back for a watched video: a person's summary and its values.
 *  Without `words` it was a video elsewhere, only said to be watched. */
export function videoResult(spec: VideoSpec, words?: readonly string[]): { summary: string; values: Record<string, string | boolean | string[]> } {
  if (words === undefined) return { summary: `Watched "${spec.title}".`, values: { exercise: "video", title: spec.title, watched: true } };
  return {
    summary: `Watched "${spec.title}".` + (words.length ? ` Words to ask about: ${words.join(", ")}.` : ""),
    values: { exercise: "video", title: spec.title, words: [...words] },
  };
}

/** The questions to think about once it's watched. */
function Questions({ questions }: { questions?: string[] }) {
  if (!questions?.length) return null;
  return (
    <div className="wf-learn-video-questions">
      <div className="wf-learn-kicker">After watching</div>
      <ol>
        {questions.map((q, i) => (
          <li key={i}>{q}</li>
        ))}
      </ol>
    </div>
  );
}

export function Video({ spec }: { spec: VideoSpec }) {
  return spec.url ? <LinkVideo spec={spec} url={spec.url} /> : <FileVideo spec={spec} />;
}

/** A video elsewhere: a card that opens it, and a button to say it's watched. */
function LinkVideo({ spec, url }: { spec: VideoSpec; url: string }) {
  const { latest } = useHost();
  const { done, sending, canSend, failed, finish } = useFinish();
  const [watched, setWatched] = useState(false);
  const open = () => {
    const openUrl = latest.current.openUrl;
    if (openUrl) openUrl(url);
    else window.open(url, "_blank", "noopener");
  };
  const send = () => {
    setWatched(true);
    const { summary, values } = videoResult(spec);
    void finish(summary, values);
  };
  return (
    <LearnFrame spec={spec}>
      <div className="wf-learn-video-card">
        <button type="button" className="wf-learn-btn wf-learn-primary" onClick={open}>
          Open video
        </button>
        {spec.minutes !== undefined && <span className="wf-learn-note">{spec.minutes} minutes</span>}
      </div>
      <Questions questions={spec.questions} />
      {!done && (!watched || failed) && (
        <div className="wf-learn-row">
          <button type="button" className="wf-learn-btn" onClick={send} disabled={sending}>
            {failed ? "Send again" : "I've watched it"}
          </button>
        </div>
      )}
      {sending && <div className="wf-learn-note">Sending…</div>}
      {(watched || done) && <FinishNote done={done} canSend={canSend} failed={failed} />}
    </LearnFrame>
  );
}

/** A video file in the conversation, played here. */
function FileVideo({ spec }: { spec: VideoSpec }) {
  const { latest, media, files } = useHost();
  const { done, sending, canSend, failed, finish } = useFinish();
  // Asked once: a host may hand out a fresh address each call, and a new
  // `src` would restart the video.
  const src = useMemo(
    () => (media && spec.artifact_id ? (latest.current.mediaUrl?.(spec.artifact_id) ?? null) : null),
    [media, spec.artifact_id, latest],
  );
  const subsId = spec.subtitles_artifact_id;

  const video = useRef<HTMLVideoElement>(null);
  const [cues, setCues] = useState<Cue[] | null>(null);
  const [subsFailed, setSubsFailed] = useState(false);
  const [current, setCurrent] = useState<number | null>(null);
  const [loop, setLoop] = useState(false);
  const [pauseAfter, setPauseAfter] = useState(false);
  const [rate, setRate] = useState(1);
  const [translation, setTranslation] = useState(true);
  const [words, setWords] = useState<string[]>([]);
  const [finished, setFinished] = useState(false);
  // The cue last played, kept while the video runs past its end (timeupdate
  // comes only a few times a second): looping and pausing go by it.
  const playing = useRef<number | null>(null);
  // The cue already paused after, so it pauses once, not on every update.
  const pausedAfter = useRef<number | null>(null);
  // Sent or sending: an ended video and the Done button send once between them.
  const sent = useRef(false);

  useEffect(() => {
    const fetchFile = latest.current.fetchFile;
    if (!subsId || !src) return;
    if (!files || !fetchFile) {
      setSubsFailed(true);
      return;
    }
    let cancelled = false;
    fetchFile(subsId)
      .then((blob) => blob.text())
      .then((text) => {
        if (cancelled) return;
        const parsed = parseVtt(text);
        if (parsed.length) setCues(parsed);
        else setSubsFailed(true);
      })
      .catch(() => {
        if (!cancelled) setSubsFailed(true);
      });
    return () => {
      cancelled = true;
    };
    // `latest` is read at call time: the fetch keys on the file alone.
  }, [subsId, files, src, latest]);

  useEffect(() => {
    if (video.current) video.current.playbackRate = rate;
  }, [rate]);

  if (!src) {
    return (
      <LearnFrame spec={spec}>
        <div className="wf-learn-note">This video can't play here.</div>
      </LearnFrame>
    );
  }

  const onTime = () => {
    const v = video.current;
    if (!v || !cues) return;
    const t = v.currentTime;
    const was = playing.current;
    const last = was === null ? undefined : cues[was];
    // Only just past the line's end: further on, the learner moved on themselves.
    if (last && t >= last.end && t < last.end + 1.5) {
      if (loop) {
        v.currentTime = last.start;
        return;
      }
      if (pauseAfter && pausedAfter.current !== was) {
        pausedAfter.current = was;
        v.pause();
      }
    }
    const at = cues.findIndex((c) => t >= c.start && t < c.end);
    if (at >= 0) {
      if (at !== was) pausedAfter.current = null;
      playing.current = at;
    }
    setCurrent(at >= 0 ? at : null);
  };

  const seek = (i: number) => {
    const v = video.current;
    const cue = cues?.[i];
    if (!v || !cue) return;
    v.currentTime = cue.start;
    playing.current = i;
    pausedAfter.current = null;
    setCurrent(i);
  };

  const pick = (word: string) => {
    video.current?.pause();
    const w = bareWord(word);
    if (!w) return;
    setWords((ws) => (ws.some((x) => x.toLocaleLowerCase() === w.toLocaleLowerCase()) ? ws : [...ws, w]));
  };

  const send = () => {
    if (sent.current || done) return;
    sent.current = true;
    const { summary, values } = videoResult(spec, words);
    void finish(summary, values);
  };

  const end = () => {
    if (done) return;
    setFinished(true);
    send();
  };

  const cue = current === null ? undefined : cues?.[current];
  const locked = done || finished;

  return (
    <LearnFrame spec={spec} extra={spec.minutes ? `${spec.minutes} min` : undefined}>
      <div className="wf-learn-video-stage">
        <video ref={video} className="wf-learn-video-player" controls preload="metadata" src={src} onTimeUpdate={onTime} onEnded={end} />
        {cues && (
          <div className="wf-learn-video-cue" lang={spec.lang} aria-live="polite">
            {cue && (
              <>
                <div className="wf-learn-video-line">
                  {cue.lines[0]!.split(/\s+/).map((w, i) => (
                    <button key={i} type="button" className="wf-learn-video-word" onClick={() => pick(w)} disabled={locked} title="Ask about this word">
                      {w}
                    </button>
                  ))}
                </div>
                {translation && cue.lines.length > 1 && <div className="wf-learn-video-translation">{cue.lines.slice(1).join(" ")}</div>}
              </>
            )}
          </div>
        )}
      </div>
      {subsFailed && <div className="wf-learn-note">The subtitles didn't load: the video plays without them.</div>}
      {cues && (
        <div className="wf-learn-row wf-learn-video-controls">
          <button type="button" className={`wf-learn-btn${loop ? " wf-learn-picked" : ""}`} aria-pressed={loop} onClick={() => setLoop((x) => !x)}>
            Loop this line
          </button>
          <button
            type="button"
            className={`wf-learn-btn${pauseAfter ? " wf-learn-picked" : ""}`}
            aria-pressed={pauseAfter}
            onClick={() => setPauseAfter((x) => !x)}
          >
            Pause after each line
          </button>
          <button type="button" className="wf-learn-btn" onClick={() => setTranslation((x) => !x)}>
            {translation ? "Hide translation" : "Show translation"}
          </button>
          <span className="wf-learn-grow" />
          <span className="wf-learn-row" role="group" aria-label="Playback speed">
            {[0.75, 1].map((r) => (
              <button
                key={r}
                type="button"
                className={`wf-learn-btn${rate === r ? " wf-learn-picked" : ""}`}
                aria-pressed={rate === r}
                onClick={() => setRate(r)}
              >
                {r}×
              </button>
            ))}
          </span>
        </div>
      )}
      {cues && (
        <div className="wf-learn-video-words">
          <div className="wf-learn-kicker">Words to ask about</div>
          {words.length ? (
            <div className="wf-learn-row">
              {words.map((w) => (
                <span key={w} className="wf-learn-chip" lang={spec.lang}>
                  {w}
                  {!locked && (
                    <button type="button" className="wf-learn-video-remove" aria-label={`Remove ${w}`} onClick={() => setWords((ws) => ws.filter((x) => x !== w))}>
                      ×
                    </button>
                  )}
                </span>
              ))}
            </div>
          ) : (
            <div className="wf-learn-note">Tap a word in the subtitles to add it here.</div>
          )}
        </div>
      )}
      {cues && (
        <ol className="wf-learn-video-transcript" aria-label="Transcript" lang={spec.lang}>
          {cues.map((c, i) => (
            <li key={i}>
              <button
                type="button"
                className={`wf-learn-video-transcript-line${i === current ? " wf-learn-video-now" : ""}`}
                aria-current={i === current ? "true" : undefined}
                onClick={() => seek(i)}
              >
                <span>{c.lines[0]}</span>
                {translation && c.lines.length > 1 && <span className="wf-learn-video-translation">{c.lines.slice(1).join(" ")}</span>}
              </button>
            </li>
          ))}
        </ol>
      )}
      {finished && <Questions questions={spec.questions} />}
      {!locked && (
        <div className="wf-learn-row">
          <button type="button" className="wf-learn-btn wf-learn-primary" onClick={end}>
            Done watching
          </button>
        </div>
      )}
      {failed && !sending && (
        <button
          type="button"
          className="wf-learn-btn wf-learn-primary"
          onClick={() => {
            sent.current = false;
            send();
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
