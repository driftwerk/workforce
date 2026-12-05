// The wf-learn renderer: one exercise, drawn by its kind.

import type { LearnSpec } from "./learn";
import { Cards } from "./learn/Cards";
import { Cloze } from "./learn/Cloze";
import { Conjugate } from "./learn/Conjugate";
import { Crossword } from "./learn/Crossword";
import { Dictation, Speak } from "./learn/Listen";
import { Match } from "./learn/Match";
import { Order } from "./learn/Order";
import { Plan, Progress } from "./learn/Overview";
import { Correction, Qa } from "./learn/Qa";
import { Quiz } from "./learn/Quiz";
import { Video } from "./learn/Video";

export default function WfLearn({ spec }: { spec: LearnSpec }) {
  switch (spec.kind) {
    case "cards":
      return <Cards spec={spec} />;
    case "quiz":
      return <Quiz spec={spec} />;
    case "cloze":
      return <Cloze spec={spec} />;
    case "match":
      return <Match spec={spec} />;
    case "order":
      return <Order spec={spec} />;
    case "qa":
      return <Qa spec={spec} />;
    case "correction":
      return <Correction spec={spec} />;
    case "conjugate":
      return <Conjugate spec={spec} />;
    case "dictation":
      return <Dictation spec={spec} />;
    case "speak":
      return <Speak spec={spec} />;
    case "video":
      return <Video spec={spec} />;
    case "crossword":
      return <Crossword spec={spec} />;
    case "plan":
      return <Plan spec={spec} />;
    case "progress":
      return <Progress spec={spec} />;
  }
}
