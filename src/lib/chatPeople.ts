import type { RouterPlan } from '../types/api';

/** Keep the labels aligned with the chat filter removal commands. */
export function personFilterChips(plan: RouterPlan): string[] {
  const chips: string[] = [];
  for (const name of plan.person_names ?? []) {
    if (name.trim()) {
      const alternative = plan.match_any_person && chips.length > 0;
      chips.push(`${alternative ? 'Or person' : 'Person'}: ${name.trim()}`);
    }
  }
  for (const name of plan.exclude_person_names ?? []) {
    if (name.trim()) chips.push(`Without: ${name.trim()}`);
  }
  return chips;
}
