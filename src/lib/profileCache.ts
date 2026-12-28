/** Shared invalidation without importing lazy views into the main bundle. */
const callbacks = new Set<() => void>();
let generation = 0;

export const profileGeneration = () => generation;
export function onProfileReset(clear: () => void) {
  callbacks.add(clear);
  return () => {
    callbacks.delete(clear);
  };
}

export function clearProfileMemory() {
  generation++;
  callbacks.forEach((clear) => clear());
}
