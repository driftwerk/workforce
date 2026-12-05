// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";

import { validateLearn, type ConjugateSpec, type CorrectionSpec, type DictationSpec, type LearnSpec, type QaSpec, type SpeakSpec } from "../learn";
import { RichHostProvider, type RichHost } from "../host";
import { Correction, Qa, qaResult, wordDiff } from "./Qa";
import { Conjugate, conjugateResult } from "./Conjugate";
import { Dictation, dictationResult, Speak, speakResult } from "./Listen";

function valid<T extends LearnSpec>(raw: unknown): T {
  const v = validateLearn(raw);
  if (!v.ok) throw new Error(v.error);
  return v.spec as T;
}

const withHost = (host: RichHost, node: ReactNode) => render(<RichHostProvider host={host}>{node}</RichHostProvider>);
const sender = () => vi.fn<NonNullable<RichHost["submitForm"]>>().mockResolvedValue(true);

afterEach(cleanup);

const QA = valid<QaSpec>({ kind: "qa", lang: "pt-BR", question: "O que você fez no fim de semana?", translation: "What did you do at the weekend?", placeholder: "Escreva aqui" });
const CORRECTION = valid<CorrectionSpec>({
  kind: "correction",
  lang: "pt-BR",
  original: "Eu fiz à praia com meu amigos.",
  corrected: "Eu fui à praia com meus amigos.",
  notes: ["Ir, not fazer: fui.", "Meus agrees with amigos."],
});
const ESTAR = valid<ConjugateSpec>({
  kind: "conjugate",
  verb: "estar",
  tense: "presente",
  forms: [
    { person: "eu", form: "estou", shown: true },
    { person: "você", form: "está" },
    { person: "nós", form: "estamos" },
    { person: "vocês", form: "estão" },
  ],
  explain: "Estar is irregular in eu.",
});
const DICT = valid<DictationSpec>({ kind: "dictation", lang: "pt-BR", text: "Vou pegar o ônibus às oito.", translation: "I'll take the bus at eight." });
const SPEAK = valid<SpeakSpec>({ kind: "speak", lang: "pt-BR", text: "Não tenho pão em casa.", translation: "I have no bread at home.", tip: "Pão is nasal." });

describe("wordDiff", () => {
  it("keeps shared words, removes before it adds, and ignores case and punctuation", () => {
    expect(wordDiff("Eu fiz à praia com meu amigos.", "eu fui à praia, com meus amigos!")).toEqual([
      { op: "same", word: "eu" },
      { op: "del", word: "fiz" },
      { op: "ins", word: "fui" },
      { op: "same", word: "à" },
      { op: "same", word: "praia," },
      { op: "same", word: "com" },
      { op: "del", word: "meu" },
      { op: "ins", word: "meus" },
      { op: "same", word: "amigos!" },
    ]);
  });

  it("counts an accent as a change, and handles an empty side", () => {
    expect(wordDiff("voce", "você")).toEqual([
      { op: "del", word: "voce" },
      { op: "ins", word: "você" },
    ]);
    expect(wordDiff("", "olá")).toEqual([{ op: "ins", word: "olá" }]);
    expect(wordDiff("olá …", "olá")).toEqual([{ op: "same", word: "olá" }]);
  });
});

describe("result builders", () => {
  it("qa: the answer, saying what it answers", () => {
    expect(qaResult(QA, "  Eu fui à praia.  ")).toEqual({
      summary: 'Answer to "O que você fez no fim de semana?": Eu fui à praia.',
      values: { exercise: "qa", question: QA.question, answer: "Eu fui à praia." },
    });
  });

  it("conjugate: counts asked forms only, an accent slip as right, a blank as wrong", () => {
    const r = conjugateResult(ESTAR, ["", "esta", "", "estam"]);
    expect(r.summary).toBe(
      'Conjugation of estar (presente): 1 of 3 right. nós: left blank, right "estamos". vocês: wrote "estam", right "estão". você: accents, wrote "esta" for "está".',
    );
    expect(r.values).toEqual({ exercise: "conjugate", verb: "estar", tense: "presente", right: 1, total: 3, wrong: ["nós: (blank) → estamos", "vocês: estam → estão"] });
  });

  it("dictation: score, what was heard, accents and words missed", () => {
    const r = dictationResult(DICT, "Vou pegar o onibus as oito");
    expect(r.summary).toBe('Dictation: 83/100. Heard "Vou pegar o onibus as oito" for "Vou pegar o ônibus às oito." (2 accents missed).');
    expect(r.values).toEqual({ exercise: "dictation", score: 83, expected: DICT.text, given: "Vou pegar o onibus as oito" });
    expect(dictationResult(DICT, "Vou pegar ônibus às oito").summary).toContain("(1 word missed)");
  });

  it("speak: the best try, how many, and what it missed", () => {
    const r = speakResult(SPEAK, ["não tenho em casa", "Não tenho pão em casa"]);
    expect(r.summary).toBe('Said "Não tenho pão em casa." Best of 2 tries: 100/100.');
    expect(r.values).toEqual({ exercise: "speak", score: 100, tries: 2, expected: SPEAK.text, heard: "Não tenho pão em casa" });
    expect(speakResult(SPEAK, ["não tenho em casa"]).summary).toBe('Said "Não tenho pão em casa." One try: 80/100. Missed: pão.');
  });
});

describe("Qa", () => {
  it("sends the trimmed answer once, then shows it read-only", async () => {
    const submitForm = sender();
    withHost({ submitForm }, <Qa spec={QA} />);
    const send = screen.getByRole("button", { name: "Send" }) as HTMLButtonElement;
    expect(send.disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Show in English" }));
    expect(screen.getByText(QA.translation!)).toBeTruthy();
    fireEvent.change(screen.getByLabelText("Your answer"), { target: { value: " Eu fui à praia. " } });
    fireEvent.click(send);
    fireEvent.click(send);
    await screen.findByText(/^Sent\./);
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith(qaResult(QA, "Eu fui à praia.").summary, qaResult(QA, "Eu fui à praia.").values);
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.getByText("Eu fui à praia.")).toBeTruthy();
  });

  it("puts what was heard in the box, and says so when nothing was", async () => {
    const listen = vi.fn<NonNullable<RichHost["listen"]>>().mockResolvedValueOnce(null).mockResolvedValueOnce({ text: "Eu fui ao cinema" });
    withHost({ submitForm: sender(), listen }, <Qa spec={QA} />);
    fireEvent.click(screen.getByRole("button", { name: "Speak your answer" }));
    await screen.findByText("Didn't catch that. Try again.");
    fireEvent.click(screen.getByRole("button", { name: "Speak your answer" }));
    await waitFor(() => expect((screen.getByLabelText("Your answer") as HTMLTextAreaElement).value).toBe("Eu fui ao cinema"));
    expect(listen).toHaveBeenCalledWith("pt-BR");
  });

  it("offers no microphone without listen, and is locked once answered", () => {
    withHost({ submitForm: sender() }, <Qa spec={QA} />);
    expect(screen.queryByRole("button", { name: "Speak your answer" })).toBeNull();
    cleanup();
    withHost({ submitForm: sender(), answered: true }, <Qa spec={QA} />);
    expect(screen.getByText("This question was answered already.")).toBeTruthy();
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});

describe("Correction", () => {
  it("strikes what was removed, marks what was added, and lists the notes", () => {
    const { container } = withHost({}, <Correction spec={CORRECTION} />);
    expect([...container.querySelectorAll("del")].map((d) => d.textContent)).toEqual(["removed: fiz", "removed: meu"]);
    expect([...container.querySelectorAll("ins")].map((d) => d.textContent)).toEqual(["added: fui", "added: meus"]);
    expect(screen.getAllByRole("listitem")).toHaveLength(2);
    expect(screen.queryByRole("button")).toBeNull();
  });
});

describe("Conjugate", () => {
  it("moves on with Enter, checks on the last, marks and sends once", async () => {
    const submitForm = sender();
    withHost({ submitForm }, <Conjugate spec={ESTAR} />);
    expect(screen.getByText("estou")).toBeTruthy();
    const voce = screen.getByLabelText("você");
    const nos = screen.getByLabelText("nós");
    const voces = screen.getByLabelText("vocês");
    fireEvent.change(voce, { target: { value: "está" } });
    fireEvent.keyDown(voce, { key: "Enter" });
    expect(document.activeElement).toBe(nos);
    fireEvent.change(nos, { target: { value: "estamos" } });
    fireEvent.change(voces, { target: { value: "estam" } });
    fireEvent.keyDown(voces, { key: "Enter" });
    await screen.findByText(/^Sent\./);
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm.mock.calls[0]![0]).toBe('Conjugation of estar (presente): 2 of 3 right. vocês: wrote "estam", right "estão".');
    expect(screen.getByText("✗ estão")).toBeTruthy();
    expect(screen.getByText(ESTAR.explain!)).toBeTruthy();
    expect((voces as HTMLInputElement).disabled).toBe(true);
  });

  it("is locked once answered", () => {
    withHost({ submitForm: sender(), answered: true }, <Conjugate spec={ESTAR} />);
    expect(screen.getByText("This was done already.")).toBeTruthy();
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});

describe("Dictation", () => {
  it("shows the sentence instead without speech", () => {
    withHost({ submitForm: sender() }, <Dictation spec={DICT} />);
    expect(screen.getByText(/Audio isn't available here/)).toBeTruthy();
    expect(screen.getByText(DICT.text)).toBeTruthy();
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("plays, plays word by word, then marks and sends once", async () => {
    const submitForm = sender();
    const speak = vi.fn<NonNullable<RichHost["speak"]>>().mockResolvedValue(undefined);
    withHost({ submitForm, speak }, <Dictation spec={DICT} />);
    expect(screen.queryByText(DICT.text)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Play" }));
    await waitFor(() => expect(speak).toHaveBeenCalledWith(DICT.text, "pt-BR"));
    await waitFor(() => expect((screen.getByRole("button", { name: "Word by word" }) as HTMLButtonElement).disabled).toBe(false));
    vi.useFakeTimers();
    try {
      fireEvent.click(screen.getByRole("button", { name: "Word by word" }));
      await act(() => vi.runAllTimersAsync());
    } finally {
      vi.useRealTimers();
    }
    expect(speak.mock.calls.slice(1).map((c) => c[0])).toEqual(["Vou", "pegar", "o", "ônibus", "às", "oito."]);
    fireEvent.change(screen.getByLabelText("What did you hear?"), { target: { value: "Vou pegar o onibus as oito" } });
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    await screen.findByText(/^Sent\./);
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith(dictationResult(DICT, "Vou pegar o onibus as oito").summary, dictationResult(DICT, "Vou pegar o onibus as oito").values);
    expect(screen.getByText(DICT.translation!)).toBeTruthy();
  });
});

describe("Speak", () => {
  it("records until Stop when the host can stop it", async () => {
    let end: (heard: { text: string }) => void = () => {};
    const listen = vi.fn<NonNullable<RichHost["listen"]>>(() => new Promise((resolve) => (end = resolve)));
    const stopListening = vi.fn(() => end({ text: "Não tenho pão em casa" }));
    withHost({ submitForm: sender(), listen, stopListening }, <Speak spec={SPEAK} />);
    fireEvent.click(screen.getByRole("button", { name: "Speak" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop, I've finished" }));
    expect(stopListening).toHaveBeenCalledTimes(1);
    await screen.findByText("100/100");
  });

  it("says the microphone isn't there without listen", () => {
    withHost({ submitForm: sender() }, <Speak spec={SPEAK} />);
    expect(screen.getByText(/Speaking practice needs the microphone/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Speak" })).toBeNull();
  });

  it("does not count a try it didn't catch, and sends the best after the third, once", async () => {
    const submitForm = sender();
    const listen = vi
      .fn<NonNullable<RichHost["listen"]>>()
      .mockRejectedValueOnce(new Error("no mic"))
      .mockResolvedValueOnce({ text: "não tenho em casa" })
      .mockResolvedValueOnce({ text: "Não tenho pão em casa" })
      .mockResolvedValueOnce({ text: "tenho casa" });
    withHost({ submitForm, listen }, <Speak spec={SPEAK} />);
    fireEvent.click(screen.getByRole("button", { name: "Speak" }));
    await screen.findByText("Didn't catch that. Try again.");
    expect(screen.queryByText(SPEAK.tip!)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Speak" }));
    await screen.findByText("80/100");
    expect(screen.getByText(SPEAK.tip!)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await screen.findByText("100/100");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await screen.findByText(/^Sent\./);
    expect(screen.queryByRole("button", { name: "Done" })).toBeNull();
    expect(submitForm).toHaveBeenCalledTimes(1);
    const want = speakResult(SPEAK, ["não tenho em casa", "Não tenho pão em casa", "tenho casa"]);
    expect(want.summary).toBe('Said "Não tenho pão em casa." Best of 3 tries: 100/100.');
    expect(submitForm).toHaveBeenCalledWith(want.summary, want.values);
  });

  it("sends early with Done, and is locked once answered", async () => {
    const submitForm = sender();
    const listen = vi.fn<NonNullable<RichHost["listen"]>>().mockResolvedValue({ text: "não tenho em casa" });
    withHost({ submitForm, listen }, <Speak spec={SPEAK} />);
    fireEvent.click(screen.getByRole("button", { name: "Speak" }));
    fireEvent.click(await screen.findByRole("button", { name: "Done" }));
    await screen.findByText(/^Sent\./);
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm.mock.calls[0]![0]).toBe('Said "Não tenho pão em casa." One try: 80/100. Missed: pão.');
    cleanup();
    withHost({ submitForm, listen, answered: true }, <Speak spec={SPEAK} />);
    expect(screen.getByText("This was practised already.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Speak" })).toBeNull();
  });
});
