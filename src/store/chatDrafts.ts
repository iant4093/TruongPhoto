import { create } from 'zustand';
import { onProfileReset } from '../lib/profileCache';

// Never persist prompts. Keep typing out of the global application store and
// bound the amount retained when the chat view is closed.
export const CHAT_PROMPT_LIMIT = 2_000;
export const MAX_CHAT_DRAFTS = 8;
type Thread = string | null;
type Drafts = ReadonlyMap<Thread, string>;
export const useChatDrafts = create<{ drafts: Drafts }>(() => ({ drafts: new Map() }));

export function clearChatDrafts() {
  useChatDrafts.setState({ drafts: new Map() });
}
onProfileReset(clearChatDrafts);

export function setChatDraft(thread: Thread, text: string): boolean {
  const previous = useChatDrafts.getState().drafts;
  if (!text) {
    if (!previous.has(thread)) return true;
  } else if (
    (!previous.has(thread) && previous.size >= MAX_CHAT_DRAFTS) ||
    text.length > CHAT_PROMPT_LIMIT * 2
  ) {
    return false;
  }
  const drafts = new Map(previous);
  if (text) drafts.set(thread, text);
  else drafts.delete(thread);
  useChatDrafts.setState({ drafts });
  return true;
}

// New Chat has no id until the first request. Keep its text with that thread
// if the answer fails, is stopped or was requested using a suggestion.
export function assignNewChatDraft(id: string) {
  const previous = useChatDrafts.getState().drafts;
  const text = previous.get(null);
  if (!text) return;
  const drafts = new Map(previous);
  drafts.delete(null);
  drafts.set(id, text);
  useChatDrafts.setState({ drafts });
}

export function clearSentChatDraft(id: string, content: string) {
  const text = useChatDrafts.getState().drafts.get(id);
  if (text && text.trim() === content.trim()) setChatDraft(id, '');
}
