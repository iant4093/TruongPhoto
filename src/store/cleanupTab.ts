import { create } from 'zustand';

/** Tabs of the Clean up page. */
export type CleanupTab = 'duplicates' | 'blurry' | 'people' | 'deleted';

/** Which Clean up tab is open (other views can deep-link into a tab). */
export const useCleanupTab = create<{ tab: CleanupTab; setTab: (tab: CleanupTab) => void }>(
  (set) => ({
    tab: 'duplicates',
    setTab: (tab) => set({ tab }),
  }),
);
