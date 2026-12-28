import { create } from 'zustand';
import { onProfileReset, profileGeneration } from '../lib/profileCache';

// A server-side job check cannot see the time between two requests for
// one selection. Keep the desktop updater waiting across all its chunks.
export const useBatchEdits = create<number>(() => 0);
onProfileReset(() => useBatchEdits.setState(0));

export async function duringBatchEdit<T>(run: () => Promise<T>): Promise<T> {
  const generation = profileGeneration();
  useBatchEdits.setState((count) => count + 1);
  try {
    return await run();
  } finally {
    if (generation === profileGeneration()) useBatchEdits.setState((count) => count - 1);
  }
}
