import '../theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import '../styles/theme.css';
import '../styles/motion.css';
import { installMotion } from '../lib/motion';
import { installAppShell } from '../lib/appShell';
import '../blockPrint';

installMotion({ imageFade: false });
installAppShell({ appName: 'TruongPhoto' });

document.body.classList.add('tauri-transparent');
document.addEventListener('contextmenu', (event) => event.preventDefault());

ReactDOM.createRoot(document.getElementById('tray-root') as HTMLElement).render(
  <React.StrictMode>
    <TrayApp />
  </React.StrictMode>,
);
