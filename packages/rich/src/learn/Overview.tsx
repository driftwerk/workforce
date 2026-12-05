// The teacher's overviews, to look at only: the plan for a session, and how
// the learner is getting on.

import type { PlanSpec, ProgressSpec } from "../learn";
import { LearnFrame } from "./common";

/** A session's plan: each step as a tile, the finished ones marked done. */
export function Plan({ spec }: { spec: PlanSpec }) {
  const done = spec.items.filter((it) => it.done).length;
  return (
    <LearnFrame spec={spec}>
      <ol className="wf-learn-plan-items">
        {spec.items.map((it, i) => (
          <li key={i} className={`wf-learn-plan-item${it.done ? " wf-learn-plan-done" : ""}`}>
            <span className="wf-learn-plan-label">{it.label}</span>
            {it.detail && <span className="wf-learn-plan-detail">{it.detail}</span>}
            {it.done && <span className="wf-learn-plan-check">✓ done</span>}
          </li>
        ))}
      </ol>
      <div className="wf-learn-note">
        {done} of {spec.items.length} done
      </div>
    </LearnFrame>
  );
}

/** How the learner is getting on: figures, then what's better and what's next. */
export function Progress({ spec }: { spec: ProgressSpec }) {
  const lists = [
    { title: "Getting better", items: spec.better },
    { title: "Next", items: spec.next },
  ].filter((l) => l.items?.length);
  return (
    <LearnFrame spec={spec}>
      <ul className="wf-learn-progress-stats">
        {spec.stats.map((s, i) => (
          <li key={i} className="wf-learn-progress-stat">
            <span className="wf-learn-progress-value">{s.value}</span>
            <span className="wf-learn-progress-label">{s.label}</span>
          </li>
        ))}
      </ul>
      {lists.length > 0 && (
        <div className="wf-learn-progress-lists">
          {lists.map((l) => (
            <div key={l.title} className="wf-learn-progress-list">
              <div className="wf-learn-kicker">{l.title}</div>
              <ul>
                {l.items!.map((item, i) => (
                  <li key={i}>{item}</li>
                ))}
              </ul>
            </div>
          ))}
        </div>
      )}
    </LearnFrame>
  );
}
