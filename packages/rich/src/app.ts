// The Library's app contract: a widget with actions the person runs with a
// click. An action calls one tool of the app's agent with arguments bound from
// the row clicked, the rows picked in a table part, or a form filled in, and
// may name the call that puts it back. The hub validates an app as it is saved
// (library::app::validate) and Desk again as it draws one; fixtures/apps holds
// the two to the same answers.

import { MAX_FORM_FIELDS, type Validated } from "./spec";
import { isKey, isRecord, readWidget, refuse, toLabel, validated, type WidgetSpec } from "./widget";

export const MAX_ACTIONS = 12;
export const MAX_PICKED = 100;
const MAX_TOOL = 128;
const FORM_FIELD_TYPES = ["text", "textarea", "email", "number", "date", "select", "checkbox", "radio", "hidden"];
const TOOL = /^[A-Za-z0-9_.-]+$/;
const HOLE = /\{(row|form|result)\.([A-Za-z0-9_]{1,64})\}/g;

export type ActionFor = "none" | "row" | "picked" | "form";
export const ACTION_FOR: readonly ActionFor[] = ["none", "row", "picked", "form"];

export interface ActionCall {
  tool: string;
  args: Record<string, unknown>;
}

export interface AppAction {
  name: string;
  label: string;
  tool: string;
  for: ActionFor;
  /** The table part whose rows it binds, counted from 1. */
  part?: number;
  args: Record<string, unknown>;
  undo?: ActionCall;
  /** The form it asks first, as a wf-form spec. */
  form?: Record<string, unknown>;
}

export interface AppSpec extends WidgetSpec {
  actions: AppAction[];
}

const takesRows = (binds: ActionFor): boolean => binds === "row" || binds === "picked";

/** A template's holes, each as [scope, key, its text]. */
function holes(value: unknown): [string, string, string][] {
  if (typeof value === "string") return [...value.matchAll(HOLE)].map((m) => [m[1], m[2], m[0]]);
  if (Array.isArray(value)) return value.flatMap(holes);
  if (isRecord(value)) return Object.values(value).flatMap(holes);
  return [];
}

const toolName = (v: unknown): string | undefined =>
  typeof v === "string" && v.length >= 1 && v.length <= MAX_TOOL && TOOL.test(v) ? v : undefined;

function argsOf(v: unknown): Record<string, unknown> | undefined {
  if (v === undefined || v === null) return {};
  return isRecord(v) ? v : undefined;
}

const partNumber = (v: unknown): number | undefined =>
  typeof v === "number" && Number.isInteger(v) && v >= 1 && v <= 0xffffffff ? v : undefined;

function tablePart(at: string, binds: ActionFor, given: unknown, widget: WidgetSpec): number {
  const isTable = (n: number): boolean => widget.parts[n - 1]?.view.kind === "table";
  if (given === undefined || given === null) {
    const first = widget.parts.findIndex((p) => p.view.kind === "table");
    return first >= 0 ? first + 1 : refuse(`${at}: a ${binds} action needs a table part to take its rows from`);
  }
  const n = partNumber(given);
  if (n === undefined || n > widget.parts.length) {
    return refuse(`${at}: "part" must be the number of one of its parts, 1 to ${widget.parts.length}`);
  }
  return isTable(n) ? n : refuse(`${at}: part ${n} isn't a table, so it has no rows to pick`);
}

function formFields(at: string, given: unknown): string[] {
  const fields = isRecord(given) ? given.fields : undefined;
  if (!Array.isArray(fields) || fields.length === 0) return refuse(`${at} needs "form", the fields it asks for`);
  if (fields.length > MAX_FORM_FIELDS) return refuse(`${at}: a form asks for at most ${MAX_FORM_FIELDS} fields`);
  return fields.reduce<string[]>((names, field, i) => {
    const name = isRecord(field) ? field.name : undefined;
    if (!isKey(name)) return refuse(`${at}: form field ${i + 1} needs "name", letters, digits and _ only`);
    const type = isRecord(field) ? field.type : undefined;
    if (typeof type !== "string" || !FORM_FIELD_TYPES.includes(type)) {
      return refuse(`${at}: form field ${i + 1}'s type must be one of ${FORM_FIELD_TYPES.join(", ")}`);
    }
    if (names.includes(name)) return refuse(`${at}: its form asks for "${name}" twice`);
    return [...names, name];
  }, []);
}

const byText = (a: [string, string], b: [string, string]): number =>
  a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0;

/** Refuses the first hole (by its text) in `args` this action can't fill. */
function checkHoles(at: string, binds: ActionFor, fields: string[], args: unknown, inUndo: boolean): void {
  const bad = holes(args)
    .map(([scope, key, text]): [string, string] | undefined => {
      if (scope === "row" && !takesRows(binds)) return [text, `${at}: ${text} needs a row, and this action isn't run on rows`];
      if (scope === "form" && !fields.includes(key)) return [text, `${at}: ${text} isn't one of its form's fields`];
      if (scope === "result" && !inUndo) {
        return [text, `${at}: ${text} can only be used in "undo", once the action has a result`];
      }
      return undefined;
    })
    .filter((b): b is [string, string] => b !== undefined)
    .sort(byText);
  if (bad.length > 0) refuse(bad[0][1]);
}

function readAction(index: number, given: unknown, widget: WidgetSpec, taken: string[]): AppAction {
  const at = `action ${index + 1}`;
  if (!isRecord(given)) return refuse(`${at} must be an object`);
  const name = given.name;
  if (!isKey(name)) return refuse(`${at} needs "name", letters, digits and _ only`);
  if (taken.includes(name)) return refuse(`${at}: there's already an action called "${name}"`);
  const label = toLabel(given.label) ?? refuse(`${at} needs "label", what its button says`);
  const tool = toolName(given.tool) ?? refuse(`${at} needs "tool", the name of the tool it runs`);
  const binds: ActionFor =
    given.for === undefined || given.for === null
      ? "none"
      : (ACTION_FOR.find((b) => b === given.for) ?? refuse(`${at}: "for" must be one of ${ACTION_FOR.join(", ")}`));
  const part = takesRows(binds) ? tablePart(at, binds, given.part, widget) : undefined;
  const names = binds === "form" ? formFields(at, given.form) : [];
  const args = argsOf(given.args) ?? refuse(`${at}: "args" must be an object`);
  const undo = readUndo(at, given.undo);
  checkHoles(at, binds, names, args, false);
  if (undo) checkHoles(at, binds, names, undo.args, true);
  return {
    name,
    label,
    tool,
    for: binds,
    ...(part !== undefined ? { part } : {}),
    args,
    ...(undo ? { undo } : {}),
    ...(binds === "form" ? { form: given.form as Record<string, unknown> } : {}),
  };
}

function readUndo(at: string, undo: unknown): ActionCall | undefined {
  if (undo === undefined || undo === null) return undefined;
  const fields = isRecord(undo) ? undo : {};
  const tool = toolName(fields.tool) ?? refuse(`${at}: "undo" needs "tool", the name of the tool that puts it back`);
  const args = argsOf(fields.args) ?? refuse(`${at}: "undo"'s "args" must be an object`);
  return { tool, args };
}

export function validateApp(value: unknown): Validated<AppSpec> {
  return validated(() => {
    const widget = readWidget(value);
    const actions = (value as Record<string, unknown>).actions;
    if (!Array.isArray(actions) || actions.length === 0) return refuse('an app needs "actions", at least one');
    if (actions.length > MAX_ACTIONS) return refuse(`an app has at most ${MAX_ACTIONS} actions`);
    return {
      ...widget,
      actions: actions.reduce<AppAction[]>(
        (done, given, i) => [...done, readAction(i, given, widget, done.map((a) => a.name))],
        [],
      ),
    };
  });
}
