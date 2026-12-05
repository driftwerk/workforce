// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import type { ReactNode } from "react";

import { validateLearn, type ClozeSpec, type LearnSpec, type MatchSpec, type OrderSpec, type QuizSpec } from "../learn";
import { RichHostProvider, type RichHost } from "../host";
import { Quiz, quizResult } from "./Quiz";
import { Cloze, clozeResult } from "./Cloze";
import { Match, matchResult } from "./Match";
import { Order, orderResult, orderTiles } from "./Order";

function spec<T extends LearnSpec>(raw: unknown): T {
  const v = validateLearn(raw);
  if (!v.ok) throw new Error(v.error);
  return v.spec as T;
}

function host(extra: Partial<RichHost> = {}): RichHost {
  return { submitForm: vi.fn().mockResolvedValue(true), ...extra };
}

function show(node: ReactNode, h: RichHost = host()) {
  const utils = render(<RichHostProvider host={h}>{node}</RichHostProvider>);
  return { ...utils, submitForm: h.submitForm as ReturnType<typeof vi.fn>, h };
}

/** Let the submit promise settle. */
const settle = () => act(async () => {});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const QUIZ = spec<QuizSpec>({
  kind: "quiz",
  title: "Ser ou estar?",
  questions: [
    { prompt: "How do you say 'I am tired'?", options: ["Eu sou cansado.", "Eu estou cansado."], answer: 1, explain: "Estar for states." },
    { prompt: "Odd one out", options: ["gato", "cão", "mesa"], answer: 2 },
  ],
});

describe("quizResult", () => {
  it("counts right answers and lists the missed ones", () => {
    const r = quizResult(QUIZ, [0, 2]);
    expect(r.summary).toBe(`Quiz (Ser ou estar?): 1 of 2 right. Missed: "How do you say 'I am tired'?" (picked "Eu sou cansado.", right "Eu estou cansado.").`);
    expect(r.values).toEqual({ exercise: "quiz", right: 1, total: 2, missed: ["How do you say 'I am tired'? → Eu sou cansado. (right: Eu estou cansado.)"] });
  });
  it("leaves out Missed when all are right", () => {
    expect(quizResult(QUIZ, [1, 2]).summary).toBe("Quiz (Ser ou estar?): 2 of 2 right.");
  });
});

describe("Quiz", () => {
  it("marks each pick, explains, and submits once at the end", async () => {
    const { submitForm, container } = show(<Quiz spec={QUIZ} />);
    expect(screen.getByText("1 of 2 · 0 right")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Eu sou cansado/ }));
    expect(screen.getByRole("button", { name: /Eu sou cansado/ }).className).toContain("wf-learn-wrong");
    expect(screen.getByRole("button", { name: /Eu estou cansado/ }).className).toContain("wf-learn-right");
    expect(screen.getByText("✓ correct")).toBeTruthy();
    expect(screen.getByText("Estar for states.")).toBeTruthy();
    // A second pick does nothing.
    fireEvent.click(screen.getByRole("button", { name: /Eu estou cansado/ }));
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    expect(submitForm).not.toHaveBeenCalled();
    // Keys pick when the block has focus.
    const body = container.querySelector(".wf-learn-quiz-body")!;
    fireEvent.keyDown(body, { key: "3" });
    expect(screen.getByText("✓ correct")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "See your score" }));
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm).toHaveBeenCalledWith(quizResult(QUIZ, [0, 2]).summary, quizResult(QUIZ, [0, 2]).values);
    await settle();
    expect(screen.getByText(/Sent\./)).toBeTruthy();
    expect(submitForm).toHaveBeenCalledTimes(1);
  });

  it("shows locked when answered already", () => {
    const h = host({ answered: true });
    show(<Quiz spec={QUIZ} />, h);
    expect(screen.getByText("This quiz was answered already.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: /cansado/ })).toBeNull();
    expect(h.submitForm).not.toHaveBeenCalled();
  });

  it("is practice only without submitForm", () => {
    show(<Quiz spec={QUIZ} />, {});
    fireEvent.click(screen.getByRole("button", { name: /Eu estou cansado/ }));
    fireEvent.click(screen.getByRole("button", { name: "Next" }));
    fireEvent.click(screen.getByRole("button", { name: /mesa/ }));
    fireEvent.click(screen.getByRole("button", { name: "See your score" }));
    expect(screen.getByText(/For practice/)).toBeTruthy();
  });
});

const CLOZE = spec<ClozeSpec>({
  kind: "cloze",
  text: "Ontem eu [[fui]] ao mercado e [[comprei]] pão. [[Você|Tu]] vens?",
  translation: "Yesterday I went to the market and bought bread.",
  explain: "Pretérito perfeito.",
});

describe("clozeResult", () => {
  it("marks right, close (counted right) and wrong gaps", () => {
    const r = clozeResult(CLOZE, ["fui", "comprou", "voce"]);
    expect(r.values).toEqual({ exercise: "cloze", right: 2, total: 3, gaps: ["fui ✓", "comprou → comprei", "voce → Você (accents)"] });
    expect(r.summary).toBe("Fill the gap: 2 of 3 right. comprou → comprei; voce → Você (accents).");
  });
  it("treats a blank as wrong", () => {
    expect(clozeResult(CLOZE, ["", "comprei", "tu"]).values.gaps).toEqual(["(blank) → fui", "comprei ✓", "tu ✓"]);
  });
});

describe("Cloze", () => {
  it("checks once, shows the translation, and submits once", async () => {
    const { submitForm } = show(<Cloze spec={CLOZE} />);
    expect(screen.queryByText(CLOZE.translation!)).toBeNull();
    fireEvent.change(screen.getByLabelText("Gap 1"), { target: { value: "fui" } });
    fireEvent.change(screen.getByLabelText("Gap 2"), { target: { value: "comprou" } });
    fireEvent.change(screen.getByLabelText("Gap 3"), { target: { value: "voce" } });
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    expect(submitForm).toHaveBeenCalledTimes(1);
    const r = clozeResult(CLOZE, ["fui", "comprou", "voce"]);
    expect(submitForm).toHaveBeenCalledWith(r.summary, r.values);
    expect(screen.getByText(CLOZE.translation!)).toBeTruthy();
    expect(screen.getByText("≈ Você")).toBeTruthy();
    expect(screen.getByText("✗ comprei")).toBeTruthy();
    expect((screen.getByLabelText("Gap 1") as HTMLInputElement).disabled).toBe(true);
    expect(screen.queryByRole("button", { name: "Check" })).toBeNull();
    await settle();
    expect(submitForm).toHaveBeenCalledTimes(1);
  });

  it("Enter moves to the next empty gap, and checks once all are filled", () => {
    const { submitForm } = show(<Cloze spec={CLOZE} />);
    expect((screen.getByRole("button", { name: "Check" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("Gap 1"), { target: { value: "fui" } });
    fireEvent.keyDown(screen.getByLabelText("Gap 1"), { key: "Enter" });
    expect(submitForm).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(screen.getByLabelText("Gap 2"));
    fireEvent.change(screen.getByLabelText("Gap 2"), { target: { value: "comprei" } });
    fireEvent.change(screen.getByLabelText("Gap 3"), { target: { value: "tú" } });
    fireEvent.keyDown(screen.getByLabelText("Gap 3"), { key: "Enter" });
    expect(submitForm).toHaveBeenCalledTimes(1);
    // Close to the second accepted answer: that one is shown.
    expect(screen.getByText("≈ Tu")).toBeTruthy();
    expect((submitForm.mock.calls[0]![1] as { gaps: string[] }).gaps[2]).toBe("tú → Tu (accents)");
  });

  it("shows locked when answered already", () => {
    const h = host({ answered: true });
    show(<Cloze spec={CLOZE} />, h);
    expect(screen.getByText(/done already/)).toBeTruthy();
    expect(screen.queryByLabelText("Gap 1")).toBeNull();
  });

  it("is practice only without submitForm", () => {
    show(<Cloze spec={CLOZE} />, {});
    for (const n of [1, 2, 3]) fireEvent.change(screen.getByLabelText(`Gap ${n}`), { target: { value: "x" } });
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    expect(screen.getByText(/For practice/)).toBeTruthy();
  });
});

const MATCH = spec<MatchSpec>({
  kind: "match",
  pairs: [
    ["gato", "cat"],
    ["cão", "dog"],
    ["casa", "house"],
  ],
});

const word = (name: string) => screen.getByRole("button", { name: new RegExp(`^${name}`) });

describe("matchResult", () => {
  it("dedupes the mixed-up words", () => {
    expect(matchResult(MATCH, 3, ["gato", "gato", "cão"])).toEqual({
      summary: "Match the pairs: 3 pairs matched with 3 mistakes. Mixed up: gato, cão.",
      values: { exercise: "match", pairs: 3, mistakes: 3, mixed_up: ["gato", "cão"] },
    });
    expect(matchResult(MATCH, 0, []).summary).toBe("Match the pairs: 3 pairs matched with no mistakes.");
  });
});

describe("Match", () => {
  it("matches pairs in either order, counts a mistake, and submits once", async () => {
    vi.useFakeTimers();
    const { submitForm } = show(<Match spec={MATCH} />);
    // A wrong pair flashes and counts.
    fireEvent.click(word("gato"));
    expect(word("gato").getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(word("dog"));
    expect(word("gato").className).toContain("wf-learn-wrong");
    expect(screen.getByText(/1 mistake/)).toBeTruthy();
    act(() => void vi.advanceTimersByTime(1000));
    expect(word("gato").className).not.toContain("wf-learn-wrong");
    // Right side first, then left.
    fireEvent.click(word("cat"));
    fireEvent.click(word("gato"));
    expect(word("gato").className).toContain("wf-learn-right");
    expect((word("gato") as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(word("cão"));
    fireEvent.click(word("dog"));
    expect(submitForm).not.toHaveBeenCalled();
    fireEvent.click(word("casa"));
    fireEvent.click(word("house"));
    expect(submitForm).toHaveBeenCalledTimes(1);
    const r = matchResult(MATCH, 1, ["gato"]);
    expect(submitForm).toHaveBeenCalledWith(r.summary, r.values);
    vi.useRealTimers();
    await settle();
    expect(screen.getByText(/Sent\./)).toBeTruthy();
  });

  it("keeps its shuffle across re-renders", () => {
    const h = host();
    const { container, rerender } = show(<Match spec={MATCH} />, h);
    const order = () => [...container.querySelectorAll(".wf-learn-match-tile")].map((b) => b.textContent);
    const before = order();
    expect(before.slice(0, 3)).not.toEqual(["gato", "cão", "casa"]);
    rerender(
      <RichHostProvider host={h}>
        <Match spec={spec<MatchSpec>(JSON.parse(JSON.stringify(MATCH)))} />
      </RichHostProvider>,
    );
    expect(order()).toEqual(before);
  });

  it("is practice only without submitForm", () => {
    show(<Match spec={MATCH} />, {});
    for (const [a, b] of MATCH.pairs) {
      fireEvent.click(word(a));
      fireEvent.click(word(b));
    }
    expect(screen.getByText("All 3 matched")).toBeTruthy();
    expect(screen.getByText(/For practice/)).toBeTruthy();
  });

  it("shows locked when answered already", () => {
    show(<Match spec={MATCH} />, host({ answered: true }));
    expect(screen.getByText(/matched already/)).toBeTruthy();
  });
});

const ORDER = spec<OrderSpec>({ kind: "order", answer: "eu não sei não", prompt: "I really don't know", explain: "Double negation." });
const ANAGRAM = spec<OrderSpec>({ kind: "order", answer: "casa", by: "letter" });

/** Taps the bank's tiles to spell `words` in order. */
function build(words: string[]) {
  for (const w of words) {
    const bank = screen.getByRole("group", { name: /to use/ });
    fireEvent.click(within(bank).getAllByRole("button", { name: w })[0]!);
  }
}

describe("orderResult", () => {
  it("is right whichever of two equal tiles went where", () => {
    expect(orderResult(ORDER, [0, 3, 2, 1]).values).toEqual({ exercise: "order", right: true, answer: "eu não sei não", given: "eu não sei não" });
  });
  it("gives the answer when wrong", () => {
    const r = orderResult(ORDER, [2, 0, 1, 3]);
    expect(r.values.right).toBe(false);
    expect(r.summary).toBe(`Put it in order: not right. Built "sei eu não não", answer "eu não sei não".`);
  });
  it("splits letters", () => {
    expect(orderTiles(ANAGRAM)).toEqual(["c", "a", "s", "a"]);
  });
});

describe("Order", () => {
  it("builds with duplicate tiles, takes a tile back, checks, and submits once", async () => {
    const { submitForm } = show(<Order spec={ORDER} />);
    expect(screen.getByText("I really don't know")).toBeTruthy();
    build(["eu", "não", "não"]);
    // Take the last tile back out of the line.
    const line = screen.getByRole("group", { name: "Your answer" });
    fireEvent.click(within(line).getAllByRole("button")[2]!);
    expect(within(line).getAllByRole("button")).toHaveLength(2);
    expect((screen.getByRole("button", { name: "Check" }) as HTMLButtonElement).disabled).toBe(true);
    build(["sei", "não"]);
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    expect(submitForm).toHaveBeenCalledTimes(1);
    expect(submitForm.mock.calls[0]![0]).toBe(`Put it in order: right, "eu não sei não".`);
    expect(submitForm.mock.calls[0]![1]).toMatchObject({ exercise: "order", right: true, given: "eu não sei não" });
    expect(screen.getByText("✓ Right.")).toBeTruthy();
    expect(screen.getByText("Double negation.")).toBeTruthy();
    await settle();
    expect(submitForm).toHaveBeenCalledTimes(1);
  });

  it("shows letters upper-case and the answer when wrong", () => {
    const { submitForm } = show(<Order spec={ANAGRAM} />);
    build(["A", "A", "C", "S"]);
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    expect(submitForm.mock.calls[0]![1]).toMatchObject({ right: false, answer: "casa", given: "aacs" });
    expect(screen.getByText(/The answer: casa/)).toBeTruthy();
  });

  it("keeps its shuffle across re-renders", () => {
    const h = host();
    const { container, rerender } = show(<Order spec={ORDER} />, h);
    const order = () => [...container.querySelectorAll(".wf-learn-order-bank button")].map((b) => b.textContent);
    const before = order();
    expect(before.join(" ")).not.toBe("eu não sei não");
    rerender(
      <RichHostProvider host={h}>
        <Order spec={spec<OrderSpec>(JSON.parse(JSON.stringify(ORDER)))} />
      </RichHostProvider>,
    );
    expect(order()).toEqual(before);
  });

  it("shows locked when answered already, practice without submitForm", () => {
    show(<Order spec={ORDER} />, host({ answered: true }));
    expect(screen.getByText(/done already/)).toBeTruthy();
    cleanup();
    show(<Order spec={ANAGRAM} />, {});
    build(["C", "A", "S", "A"]);
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    expect(screen.getByText(/For practice/)).toBeTruthy();
  });
});
