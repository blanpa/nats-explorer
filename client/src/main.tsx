import React from 'react';
import ReactDOM from 'react-dom/client';
import { useAuth } from './lib/auth';
import { bootstrapStorage, setPersistErrorHandler } from './lib/storage';
import './index.css';

/**
 * The stores read localStorage when their modules are evaluated, so the app
 * (and everything it imports) is loaded only after the backend settings have
 * been copied into localStorage.
 */
async function start() {
  await bootstrapStorage().catch(() => true);
  const [{ default: App }, { toast }] = await Promise.all([import('./App'), import('./components/ui/Toast')]);
  setPersistErrorHandler(message => toast.error('Settings not saved', message));
  ReactDOM.createRoot(document.getElementById('root')!).render(
    <React.StrictMode>
      <App />
    </React.StrictMode>,
  );
  // Hydrate again after every login: what the backend hands out depends on the
  // account, a viewer for one gets the connections without their credentials.
  useAuth.subscribe((s, prev) => {
    if (s.authenticated && !prev.authenticated) bootstrapStorage().then(rehydrate);
  });
}

async function rehydrate() {
  const [
    { useSavedConnections },
    { useSavedRequests },
    { loadSavedConnections },
    { loadSavedRequests },
    { useStore, EXPLORER_WIDTH, HISTORY_RAIL_WIDTH, readWidth },
    { applyTheme, readTheme },
    { readSetting },
    { useDecoders },
    { useBookmarks },
  ] = await Promise.all([
    import('./store/savedConnections'),
    import('./store/savedRequests'),
    import('./lib/savedConnections'),
    import('./lib/savedRequests'),
    import('./store'),
    import('./lib/theme'),
    import('./lib/utils'),
    import('./lib/decoders'),
    import('./lib/bookmarks'),
  ]);
  useSavedConnections.setState({ items: loadSavedConnections() });
  useSavedRequests.setState({ items: loadSavedRequests() });
  useDecoders.getState().reload();
  useBookmarks.getState().reload();
  const theme = readTheme();
  applyTheme(theme);
  useStore.setState({
    theme,
    hideSystemSubjects: readSetting('ne.hideSystemSubjects', true),
    treePreview: readSetting('ne.treePreview', false),
    explorerWidth: readWidth('ne.explorerWidth', EXPLORER_WIDTH),
    historyRailWidth: readWidth('ne.historyRailWidth', HISTORY_RAIL_WIDTH),
  });
}

start();
