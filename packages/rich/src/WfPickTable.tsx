// A widget's table part whose rows the person picks, or acts on one at a
// time, for an app's actions. Rows are named by their place in the feed's
// frame, which is the order they are drawn in.

import { useEffect, useMemo, useRef } from "react";

import { inferColumnTypes, type InlineTableSpec } from "./spec";
import { columnStyle, displayCell } from "./WfTable";

export interface RowAction {
  name: string;
  label: string;
}

/** How a table part's rows are picked and acted on. */
export interface Picking {
  picked: ReadonlySet<number>;
  /** Given when its rows can be picked. */
  onPick?: (picked: ReadonlySet<number>) => void;
  rowActions?: readonly RowAction[];
  onRow?: (action: string, row: number) => void;
  disabled?: boolean;
}

function PickAll({ count, picking }: { count: number; picking: Picking }) {
  const box = useRef<HTMLInputElement>(null);
  const all = count > 0 && picking.picked.size === count;
  const some = picking.picked.size > 0 && !all;
  useEffect(() => {
    if (box.current) box.current.indeterminate = some;
  }, [some]);
  return (
    <input
      ref={box}
      type="checkbox"
      aria-label="Pick every row"
      checked={all}
      disabled={picking.disabled || count === 0}
      onChange={() => picking.onPick?.(new Set(all ? [] : Array.from({ length: count }, (_, i) => i)))}
    />
  );
}

export default function WfPickTable({ spec, picking }: { spec: InlineTableSpec; picking: Picking }) {
  const types = useMemo(() => inferColumnTypes(spec), [spec]);
  const styles = useMemo(
    () => spec.columns.map((col, i) => columnStyle(col, types[i], spec.rows, i)),
    [spec, types],
  );
  const aligns = useMemo(
    () => spec.columns.map((col, i) => col.align ?? (types[i] === "number" ? "right" : "left")),
    [spec, types],
  );
  const { onPick, rowActions = [], onRow, disabled } = picking;
  const toggle = (row: number) => {
    const next = new Set(picking.picked);
    if (!next.delete(row)) next.add(row);
    onPick?.(next);
  };
  return (
    <div className="wf-rt wf-pick">
      <div className="wf-tablewrap">
        <table>
          <thead>
            <tr>
              {onPick && (
                <th className="wf-pick-box">
                  <PickAll count={spec.rows.length} picking={picking} />
                </th>
              )}
              {spec.columns.map((col, i) => (
                <th key={i} style={{ textAlign: aligns[i] }}>
                  {col.label}
                </th>
              ))}
              {rowActions.length > 0 && onRow && <th className="wf-pick-acts" aria-label="Actions" />}
            </tr>
          </thead>
          <tbody>
            {spec.rows.map((row, r) => (
              <tr key={r} className={picking.picked.has(r) ? "wf-picked" : undefined}>
                {onPick && (
                  <td className="wf-pick-box">
                    <input
                      type="checkbox"
                      aria-label={`Pick row ${r + 1}`}
                      checked={picking.picked.has(r)}
                      disabled={disabled}
                      onChange={() => toggle(r)}
                    />
                  </td>
                )}
                {row.map((cell, i) => (
                  <td key={i} style={{ textAlign: aligns[i] }}>
                    {displayCell(cell, types[i], styles[i])}
                  </td>
                ))}
                {rowActions.length > 0 && onRow && (
                  <td className="wf-pick-acts">
                    {rowActions.map((a) => (
                      <button
                        key={a.name}
                        type="button"
                        className="wf-rt-btn"
                        disabled={disabled}
                        onClick={() => onRow(a.name, r)}
                      >
                        {a.label}
                      </button>
                    ))}
                  </td>
                )}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
