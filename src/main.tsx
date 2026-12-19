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

// Share links (`/s/<token>`) open a read-only album page without signing in.
const sharedAlbumToken = sharedAlbumTokenFromPath(window.location.pathname);

ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
  <React.StrictMode>
    <ErrorBoundary>
      {sharedAlbumToken ? <PublicAlbumView token={sharedAlbumToken} /> : <App />}
    </ErrorBoundary>
  </React.StrictMode>,
);
