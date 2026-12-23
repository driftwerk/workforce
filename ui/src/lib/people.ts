import type { ComboboxOption } from "@/components/permissions/combobox";
import type { Person } from "./api/identities";

const labelOf = (person: Person) => person.display_name || person.email || person.id;

/** Picker options for `people`: each told apart by their email or, where that
 * isn't readable and a name is shared, by the start of their id. */
export function personOptions(people: readonly Person[]): ComboboxOption[] {
  const named = new Map<string, number>();
  for (const person of people) {
    named.set(labelOf(person), (named.get(labelOf(person)) ?? 0) + 1);
  }
  return people.map((person) => {
    const label = labelOf(person);
    const shared = (named.get(label) ?? 0) > 1;
    return {
      value: person.id,
      label,
      sub: person.email ?? (shared ? person.id.slice(0, 8) : undefined),
    };
  });
}

/** An option on one line, with what tells it apart. */
export const optionText = ({ label, sub }: ComboboxOption) => (sub ? `${label} (${sub})` : label);

/** `options` by name, the person `self` first. */
export function selfFirst(options: readonly ComboboxOption[], self?: string): ComboboxOption[] {
  return [...options].sort(
    (a, b) =>
      Number(b.value === self) - Number(a.value === self) || a.label.localeCompare(b.label),
  );
}
