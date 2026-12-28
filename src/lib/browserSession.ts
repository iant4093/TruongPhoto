import { isTauri } from './tauri';

// Browser tabs share the session cookie. This is only an invalidation signal.
// No profile, cookie or PIN is written here. Only the server can open the library.
const SHARED = 'tp.librarySession';
const TAB_PENDING = 'tp.signOutPending';
type Notice = 'signing-out' | 'signed-out' | 'signed-in';

function sharedMarker(): string | null {
  try {
    return isTauri() ? null : localStorage.getItem(SHARED);
  } catch {
    return null;
  }
}

function rememberInTab(pending: boolean) {
  try {
    if (pending) sessionStorage.setItem(TAB_PENDING, '1');
    else sessionStorage.removeItem(TAB_PENDING);
  } catch {
    // Restricted storage. In-memory teardown still applies.
  }
}

export function signOutInterrupted() {
  if (sharedMarker() === 'signing-out') return true;
  try {
    return sessionStorage.getItem(TAB_PENDING) === '1';
  } catch {
    return false;
  }
}

let observed: string | null = null;

export function shareSessionChange(notice: Notice) {
  if (!isTauri()) {
    try {
      // Consecutive sign-ins can change profiles even without an intervening sign-out.
      const marker = notice === 'signed-in' ? `signed-in-${Date.now()}` : notice;
      localStorage.setItem(SHARED, marker);
      observed = marker;
      rememberInTab(false);
      return;
    } catch {
      // Still protect this tab on reload if local storage is unavailable.
    }
  }
  rememberInTab(notice === 'signing-out');
}

export function watchSessionChanges(onChange: (notice: Notice) => void) {
  if (isTauri()) return () => {};
  observed = sharedMarker();
  const sync = () => {
    // Re-read the latest value. A queued event can belong to an earlier
    // session, especially when restoring a background or frozen tab.
    const next = sharedMarker();
    if (!next || next === observed) return;
    observed = next;
    const notice = next.startsWith('signed-in-') ? 'signed-in' : next;
    if (notice !== 'signing-out' && notice !== 'signed-out' && notice !== 'signed-in') return;
    rememberInTab(false);
    onChange(notice);
  };
  const onStorage = (event: StorageEvent) => {
    if (event.key === SHARED) sync();
  };
  const onVisible = () => {
    if (!document.hidden) sync();
  };
  window.addEventListener('storage', onStorage);
  window.addEventListener('pageshow', sync);
  document.addEventListener('visibilitychange', onVisible);
  return () => {
    window.removeEventListener('storage', onStorage);
    window.removeEventListener('pageshow', sync);
    document.removeEventListener('visibilitychange', onVisible);
  };
}
