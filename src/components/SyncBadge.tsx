import { useEffect, useState } from 'react';
import * as api from '../api/client';
import { useStore } from '../stores/store';
import { Icon } from './icons';
import SyncJournalCard from './SyncJournalCard';

export default function SyncBadge({ onOpenConflicts, onOpenSettings }: {
  onOpenConflicts: () => void; onOpenSettings: () => void;
}) {
  const syncStatus = useStore((s) => s.syncStatus);
  const updateInfo = useStore((s) => s.updateInfo);
  const hideBadge = useStore((s) => s.prefs?.hideConnectionIndicator === 'enable');
  const stale = useStore((s) => s.stalePieces);
  const [conflicts, setConflicts] = useState(0);
  const [journalOpen, setJournalOpen] = useState(false);
  useEffect(() => {
    api.listConflicts().then((c) => setConflicts(Array.isArray(c) ? c.length : 0));
  }, [syncStatus]);
  if (!syncStatus || hideBadge) return null;
  const state = conflicts > 0 ? 'conflict' : syncStatus.pending > 0 ? 'pending' : 'synced';
  const shownError = syncStatus.lastPullError ?? syncStatus.lastError;
  const anyStale = stale && (stale.categories || stale.prefs || stale.branding);
  const divergences = syncStatus.divergences ?? 0;
  return (
    <>
      <footer id="sync-badge" className={state} title={shownError ?? undefined}>
        {updateInfo?.available && (
          <button className="update-chip" onClick={onOpenSettings}><Icon name="arrow-up" size={11}/> {updateInfo.latest}</button>
        )}
        <span className="dot" />
        {state === 'conflict' && <button onClick={onOpenConflicts}>{conflicts} conflicts</button>}
        {state === 'pending' && <span>{syncStatus.pending} pending</span>}
        {state === 'synced' && <span>synced</span>}
        {divergences > 0 && (
          <button className="sync-divergence-chip" onClick={() => setJournalOpen(true)}>
            <Icon name="alert-triangle" size={11} /> {divergences} divergence{divergences === 1 ? '' : 's'}
          </button>
        )}
        {anyStale && <span className="sync-stale">· stale data</span>}
        {shownError && <span className="sync-error">— {shownError}</span>}
        <button onClick={() => api.triggerSync()}>sync now</button>
      </footer>
      <SyncJournalCard open={journalOpen} onClose={() => setJournalOpen(false)} />
    </>
  );
}