// @vitest-environment jsdom
//
// wf-learn video, crossword, plan and progress.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import type { ReactNode } from "react";

import { RichHostProvider, type RichHost } from "../host";
import { validateLearn, type CrosswordSpec, type LearnSpec, type PlanSpec, type ProgressSpec, type VideoSpec } from "../learn";
import { crosswordResult, Crossword, markLetter } from "./Crossword";
import { Plan, Progress } from "./Overview";
import { bareWord, parseVtt, Video, videoResult } from "./Video";

const VID = "art_0123456789abcdef0123456789abcdef";
const SUBS = "art_ffffffffffffffffffffffffffffffff";

function spec<T extends LearnSpec>(raw: object): T {
  const v = validateLearn(raw);
  if (!v.ok) throw new Error(v.error);
  return v.spec as T;
}

const withHost = (host: RichHost, node: ReactNode) => render(<RichHostProvider host={host}>{node}</RichHostProvider>);

beforeEach(() => {
  vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("parseVtt", () => {
  it("reads cues with ids, hours, settings and two lines", () => {
    const cues = parseVtt(
      "WEBVTT\n\n1\n00:00:01.000 --> 00:00:03.500 line:85% align:center\nUm pão de queijo, por favor.\nA cheese bread, please.\n\n" +
        "intro-2\n01:02:03.004 --> 01:02:05.000\nMe vê um café.\n",
    );
    expect(cues).toEqual([
      { start: 1, end: 3.5, lines: ["Um pão de queijo, por favor.", "A cheese bread, please."] },
      { start: 3723.004, end: 3725, lines: ["Me vê um café."] },
    ]);
  });

  it("takes MM:SS.mmm, a BOM, CRLF and a header with text", () => {
    const cues = parseVtt("﻿WEBVTT - Na padaria\r\n\r\n00:05.250 --> 00:07.000\r\nOlá\r\n");
    expect(cues).toEqual([{ start: 5.25, end: 7, lines: ["Olá"] }]);
  });

  it("skips NOTE, STYLE and REGION blocks", () => {
    const cues = parseVtt(
      "WEBVTT\n\nNOTE written by hand\nover two lines\n\nSTYLE\n::cue { color: red }\n\nREGION\nid:fred\n\n00:00.000 --> 00:01.000\nSim\n",
    );
    expect(cues).toEqual([{ start: 0, end: 1, lines: ["Sim"] }]);
  });

  it("strips tags and decodes entities", () => {
    const [cue] = parseVtt(
      "WEBVTT\n\n00:00.000 --> 00:02.000\n<v.loud Ana>Pão <i>&amp;</i> <c.yellow>café</c></v>\n<00:00:01.000>bread &lt;and&gt;&nbsp;coffee\n",
    );
    expect(cue!.lines).toEqual(["Pão & café", "bread <and> coffee"]);
  });

  it("drops a block without a readable timing line", () => {
    expect(parseVtt("WEBVTT\n\nnonsense\nmore\n\n00:00 --> 00:01\nno millis\n")).toEqual([]);
    expect(parseVtt("")).toEqual([]);
  });
});

describe("video helpers", () => {
  it("strips punctuation at a word's ends only", () => {
    expect(bareWord("vê,")).toBe("vê");
    expect(bareWord("«d'água»")).toBe("d'água");
    expect(bareWord("...")).toBe("");
  });

  it("says what was watched and the words picked out", () => {
    const v = spec<VideoSpec>({ kind: "video", title: "Na padaria", artifact_id: VID });
    expect(videoResult(v, ["pão de queijo", "me vê"]).summary).toBe('Watched "Na padaria". Words to ask about: pão de queijo, me vê.');
    expect(videoResult(v, []).summary).toBe('Watched "Na padaria".');
    expect(videoResult(v, ["vê"]).values).toEqual({ exercise: "video", title: "Na padaria", words: ["vê"] });
  });
});

describe("Video, a link", () => {
  const link = spec<VideoSpec>({ kind: "video", title: "Na padaria", url: "https://example.com/v", minutes: 4, questions: ["O que ela pede?"] });

  it("opens through the host and sends once", async () => {
    const openUrl = vi.fn();
    const submitForm = vi.fn(async () => true);
    withHost({ openUrl, submitForm }, <Video spec={link} />);
    expect(screen.getByText("O que ela pede?")).toBeTruthy();
    expect(screen.getByText("After watching")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Open video" }));
    expect(openUrl).toHaveBeenCalledWith("https://example.com/v");
    fireEvent.click(screen.getByRole("button", { name: "I've watched it" }));
    await screen.findByText(/Sent\./);
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith('Watched "Na padaria".', { exercise: "video", title: "Na padaria", watched: true });
    expect(screen.queryByRole("button", { name: "I've watched it" })).toBeNull();
  });

  it("opens a new tab without a host opener", () => {
    const open = vi.spyOn(window, "open").mockImplementation(() => null);
    withHost({}, <Video spec={link} />);
    fireEvent.click(screen.getByRole("button", { name: "Open video" }));
    expect(open).toHaveBeenCalledWith("https://example.com/v", "_blank", "noopener");
  });
});

describe("Video, a file", () => {
  const file = spec<VideoSpec>({
    kind: "video",
    title: "Na padaria",
    artifact_id: VID,
    subtitles_artifact_id: SUBS,
    questions: ["O que ela pede?"],
  });
  const VTT = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nMe vê um pão de queijo.\nGive me a cheese bread.\n\n00:00:03.000 --> 00:00:05.000\nClaro!\nOf course!\n";

  const play = (video: HTMLVideoElement, t: number) => {
    Object.defineProperty(video, "currentTime", { value: t, writable: true, configurable: true });
    fireEvent.timeUpdate(video);
  };

  it("says so when the host can't play it", () => {
    withHost({ submitForm: vi.fn() }, <Video spec={file} />);
    expect(screen.getByText("This video can't play here.")).toBeTruthy();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("draws the cue, collects tapped words and sends them once", async () => {
    let n = 0;
    const mediaUrl = vi.fn(() => `https://media.test/v.mp4?${n++}`);
    const fetchFile = vi.fn(async () => ({ text: () => Promise.resolve(VTT) }) as unknown as Blob);
    const submitForm = vi.fn(async () => true);
    const { container } = withHost({ mediaUrl, fetchFile, submitForm }, <Video spec={file} />);
    const video = container.querySelector("video")!;
    expect(video.getAttribute("src")).toBe("https://media.test/v.mp4?0");
    expect(mediaUrl).toHaveBeenCalledWith(VID);
    expect(container.querySelector("track")).toBeNull();
    await screen.findByRole("list", { name: "Transcript" });
    expect(fetchFile).toHaveBeenCalledWith(SUBS);

    play(video, 1.5);
    const word = await screen.findByRole("button", { name: "vê" });
    expect(screen.getAllByText("Give me a cheese bread.").length).toBeGreaterThan(0);
    expect(mediaUrl).toHaveBeenCalledTimes(1);
    fireEvent.click(word);
    expect(HTMLMediaElement.prototype.pause).toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "queijo." }));
    fireEvent.click(screen.getByRole("button", { name: "Me" }));
    expect(screen.getByRole("button", { name: "Remove queijo" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Remove Me" }));
    expect(screen.queryByRole("button", { name: "Remove Me" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Hide translation" }));
    expect(screen.queryByText("Give me a cheese bread.")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Done watching" }));
    fireEvent.ended(video);
    await screen.findByText(/Sent\./);
    expect(screen.getByText("O que ela pede?")).toBeTruthy();
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith('Watched "Na padaria". Words to ask about: vê, queijo.', {
      exercise: "video",
      title: "Na padaria",
      words: ["vê", "queijo"],
    });
  });

  it("loops a line and seeks from the transcript", async () => {
    const fetchFile = vi.fn(async () => ({ text: () => Promise.resolve(VTT) }) as unknown as Blob);
    const { container } = withHost({ mediaUrl: () => "v.mp4", fetchFile }, <Video spec={file} />);
    const video = container.querySelector("video")!;
    await screen.findByRole("list", { name: "Transcript" });
    play(video, 1.2);
    fireEvent.click(screen.getByRole("button", { name: "Loop this line" }));
    play(video, 3.1);
    expect(video.currentTime).toBe(1);
    const transcript = within(screen.getByRole("list", { name: "Transcript" }));
    fireEvent.click(transcript.getByRole("button", { name: /Claro!/ }));
    expect(video.currentTime).toBe(3);
    expect(transcript.getByRole("button", { name: /Claro!/ }).getAttribute("aria-current")).toBe("true");
  });

  it("says the subtitles can't load when the host can't fetch files", () => {
    withHost({ mediaUrl: () => "v.mp4" }, <Video spec={file} />);
    expect(screen.getByText(/subtitles didn't load/)).toBeTruthy();
  });

  it("keeps the plain player when the subtitles fail", async () => {
    const fetchFile = vi.fn(async () => {
      throw new Error("gone");
    });
    const { container } = withHost({ mediaUrl: () => "v.mp4", fetchFile }, <Video spec={file} />);
    await screen.findByText(/subtitles didn't load/);
    expect(container.querySelector("video")).toBeTruthy();
    expect(screen.queryByRole("list", { name: "Transcript" })).toBeNull();
  });
});

describe("Crossword", () => {
  // S O L
  // U # U
  // A V A
  const xw = spec<CrosswordSpec>({
    kind: "crossword",
    entries: [
      { answer: "sol", clue: "sun", row: 0, col: 0, dir: "across" },
      { answer: "sua", clue: "your (f.)", row: 0, col: 0, dir: "down" },
      { answer: "lua", clue: "moon", row: 0, col: 2, dir: "down" },
      { answer: "ava", clue: "a name", row: 2, col: 0, dir: "across" },
    ],
  });
  const accented = spec<CrosswordSpec>({
    kind: "crossword",
    entries: [
      { answer: "pão", clue: "bread", row: 0, col: 0, dir: "across" },
      { answer: "pé", clue: "foot", row: 0, col: 0, dir: "down" },
    ],
  });

  const cell = (r: number, c: number) => screen.getByLabelText(new RegExp(`^Row ${r}, column ${c}\\b`)) as HTMLInputElement;
  const type = (r: number, c: number, ch: string) => fireEvent.change(cell(r, c), { target: { value: ch } });

  it("marks letters right, close and wrong", () => {
    expect(markLetter("A", "A")).toBe("right");
    expect(markLetter("a", "Ã")).toBe("close");
    expect(markLetter("O", "Ã")).toBe("wrong");
    expect(markLetter("", "A")).toBe("wrong");
  });

  it("sums up right words, reveals and misses", () => {
    const all = [
      ["S", "O", "L"],
      ["U", "", "U"],
      ["A", "V", "A"],
    ];
    expect(crosswordResult(xw, all, false).summary).toBe("Crossword: 4 of 4 words right.");
    const missing = [
      ["S", "O", "L"],
      ["U", "", ""],
      ["A", "V", "A"],
    ];
    const r = crosswordResult(xw, missing, true);
    expect(r.summary).toBe("Crossword: 3 of 4 right; revealed. Missed: LUA (moon).");
    expect(r.values).toEqual({ exercise: "crossword", right: 3, total: 4, missed: ["LUA"], revealed: true });
  });

  it("numbers cells and lists clues", () => {
    withHost({}, <Crossword spec={xw} />);
    expect(cell(1, 1).getAttribute("aria-label")).toBe("Row 1, column 1, 1 across, 1 down");
    expect(screen.getByText("Across")).toBeTruthy();
    expect(screen.getByText("Down")).toBeTruthy();
    expect(screen.getByRole("button", { name: /moon/ })).toBeTruthy();
  });

  it("advances as it's typed, goes back on Backspace, and turns on a second click", () => {
    withHost({}, <Crossword spec={xw} />);
    fireEvent.click(cell(1, 1));
    type(1, 1, "s");
    expect(cell(1, 1).value).toBe("S");
    expect(document.activeElement).toBe(cell(1, 2));
    type(1, 2, "o");
    expect(document.activeElement).toBe(cell(1, 3));
    fireEvent.keyDown(cell(1, 3), { key: "Backspace" });
    expect(document.activeElement).toBe(cell(1, 2));
    expect(cell(1, 2).value).toBe("");
    // Typing beside a letter already there replaces it.
    fireEvent.change(cell(1, 1), { target: { value: "OS" } });
    expect(cell(1, 1).value).toBe("O");
    // Clicking a cell twice where two words cross runs down instead.
    fireEvent.click(cell(1, 1));
    fireEvent.click(cell(1, 1));
    type(1, 1, "s");
    expect(document.activeElement).toBe(cell(2, 1));
    // A cell starting a down word only runs down.
    fireEvent.click(cell(1, 3));
    type(1, 3, "l");
    expect(document.activeElement).toBe(cell(2, 3));
    // Clicking a clue goes to its first cell.
    fireEvent.click(screen.getByRole("button", { name: /a name/ }));
    expect(document.activeElement).toBe(cell(3, 1));
  });

  it("sends once a full grid is checked", async () => {
    const submitForm = vi.fn(async () => true);
    withHost({ submitForm }, <Crossword spec={xw} />);
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    expect(submitForm).not.toHaveBeenCalled();
    expect(screen.getByText(/Fill every square/)).toBeTruthy();
    const want = [
      ["S", "O", "L"],
      ["U", "", "U"],
      ["A", "V", "E"],
    ];
    want.forEach((row, r) => row.forEach((ch, c) => ch && type(r + 1, c + 1, ch)));
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    await screen.findByText(/Sent\./);
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith("Crossword: 2 of 4 words right. Missed: LUA (moon), AVA (a name).", {
      exercise: "crossword",
      right: 2,
      total: 4,
      missed: ["LUA", "AVA"],
      revealed: false,
    });
    expect(cell(3, 3).closest(".wf-learn-wrong")).toBeTruthy();
    expect(cell(3, 3).getAttribute("aria-label")).toMatch(/not right$/);
    expect(cell(3, 3).readOnly).toBe(true);
    expect(screen.queryByRole("button", { name: "Check" })).toBeNull();
  });

  it("counts a missing accent as close, and right", async () => {
    const submitForm = vi.fn(async () => true);
    withHost({ submitForm }, <Crossword spec={accented} />);
    type(1, 1, "P");
    type(1, 2, "A");
    type(1, 3, "O");
    type(2, 1, "e");
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    await screen.findByText(/Sent\./);
    expect(cell(1, 1).closest(".wf-learn-right")).toBeTruthy();
    expect(cell(1, 2).closest(".wf-learn-close")).toBeTruthy();
    expect(cell(2, 1).closest(".wf-learn-close")).toBeTruthy();
    expect(cell(1, 2).getAttribute("aria-label")).toMatch(/check the accents$/);
    expect(submitForm).toHaveBeenCalledWith("Crossword: 2 of 2 words right.", expect.objectContaining({ right: 2, missed: [] }));
  });

  it("reveals the answers and sends what was had", async () => {
    const submitForm = vi.fn(async () => true);
    withHost({ submitForm }, <Crossword spec={accented} />);
    type(1, 1, "P");
    type(1, 2, "a");
    type(1, 3, "o");
    fireEvent.click(screen.getByRole("button", { name: "Reveal" }));
    await screen.findByText(/Sent\./);
    expect(cell(1, 3).value).toBe("O");
    expect(cell(2, 1).value).toBe("É");
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith("Crossword: 1 of 2 right; revealed. Missed: PÉ (foot).", {
      exercise: "crossword",
      right: 1,
      total: 2,
      missed: ["PÉ"],
      revealed: true,
    });
  });
});

describe("Plan and Progress", () => {
  it("draws the plan with what's done", () => {
    const plan = spec<PlanSpec>({
      kind: "plan",
      items: [
        { label: "Warm up", detail: "5 cards", done: true },
        { label: "Video", done: true },
        { label: "Crossword" },
        { label: "Chat" },
      ],
    });
    withHost({}, <Plan spec={plan} />);
    expect(screen.getByText("2 of 4 done")).toBeTruthy();
    expect(screen.getAllByText("✓ done")).toHaveLength(2);
    expect(screen.getByText("5 cards")).toBeTruthy();
  });

  it("draws progress, leaving out lists it hasn't", () => {
    const p = spec<ProgressSpec>({ kind: "progress", stats: [{ label: "Words learnt", value: 120 }, { label: "Streak", value: "6 days" }], next: ["Past tense"] });
    withHost({}, <Progress spec={p} />);
    expect(screen.getByText("120")).toBeTruthy();
    expect(screen.getByText("6 days")).toBeTruthy();
    expect(screen.getByText("Next")).toBeTruthy();
    expect(screen.getByText("Past tense")).toBeTruthy();
    expect(screen.queryByText("Getting better")).toBeNull();
  });
});
