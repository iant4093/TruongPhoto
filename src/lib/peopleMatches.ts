import type { PersonMergeSuggestion, PersonSummary } from '../types/api';

export interface MatchGroup {
  keep: PersonSummary;
  candidates: PersonMergeSuggestion[];
}

/**
 * Each profile has one role in a round, either a card owner or one of its matches.
 * A → B and B → C do not establish that A and C match. Keep alternatives in
 * the response so they can be considered after a decision frees a profile.
 */
export function groupSuggestions(items: PersonMergeSuggestion[]): MatchGroup[] {
  const groups = new Map<string, MatchGroup>();
  const placed = new Set<string>();
  const sorted = items
    .filter((s) => s?.keep?.id && s?.merge?.id)
    .sort((a, b) => b.similarity - a.similarity);
  for (const s of sorted) {
    if (
      s.keep.id === s.merge.id ||
      placed.has(s.merge.id) ||
      placed.has(s.keep.id) ||
      groups.has(s.merge.id)
    )
      continue;
    placed.add(s.merge.id);
    const group = groups.get(s.keep.id) ?? { keep: s.keep, candidates: [] };
    group.candidates.push(s);
    groups.set(s.keep.id, group);
  }
  return [...groups.values()].sort(
    (a, b) =>
      Number(Boolean(b.keep.name)) - Number(Boolean(a.keep.name)) ||
      b.keep.face_count - a.keep.face_count,
  );
}
