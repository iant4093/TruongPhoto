import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import App from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import { ensureWindowStateWatcher } from './components/WindowControls';
import { PublicAlbumView, sharedAlbumTokenFromPath } from './components/views/PublicAlbumView';
import { isTauri } from './lib/tauri';
import './styles/theme.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import { installAppShell } from './lib/appShell';
import './blockPrint';
import { importLocalStorage, loadAppSettings } from './lib/appSettings';
import { initialPage } from './lib/lastPage';
import { useAppStore } from './store/useAppStore';
import type { NavTab } from './types/api';

const PAGES: readonly NavTab[] = [
  'timeline',
  'chat',
  'people',
  'albums',
  'favorites',
  'map',
  'memories',
  'duplicates',
  'trash',
  'settings',
];

installMotion({ imageFade: false });
installAppShell({ appName: 'TruongPhoto', main: true });

if (isTauri()) {
  const isMac = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
  if (!isMac) {
    document.body.classList.add('tauri-transparent');
    document.body.style.background = '';
    document.documentElement.classList.add('tauri-frameless');
  }
  ensureWindowStateWatcher();
}

// settings.json is read once before the first paint, then the app reopens on the last page.
await loadAppSettings();
importLocalStorage({ 'tp.onThisDay.hiddenDate': 'ui.onThisDay.hiddenDate' });
useAppStore.setState({ activeNav: initialPage(PAGES, 'timeline') });

// Share links (`/s/<token>`) open a read-only album page without signing in.
const sharedAlbumToken = sharedAlbumTokenFromPath(window.location.pathname);

ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
  <React.StrictMode>
    <ErrorBoundary>
      {sharedAlbumToken ? <PublicAlbumView token={sharedAlbumToken} /> : <App />}
    </ErrorBoundary>
  </React.StrictMode>,
);
