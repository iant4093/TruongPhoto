// Match the server's lookup keys, including accents entered as combining
// marks. Preserve the entered spelling and never infer a merge from a name.
export function personLookupKey(name?: string | null): string {
  return (name ?? '').trim().replace(/\s+/gu, ' ').normalize('NFC').toLowerCase();
}
