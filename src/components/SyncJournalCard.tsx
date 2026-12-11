import { useEffect, useState } from 'react';
import * as api from '../api/client';
import type { SyncDivergenceDto, SyncJournalEntryDto } from '../api/types';
import { Icon } from './icons';

export interface SyncJournalCardProps {
  open: boolean;
  onClose: () => void;
}

export default function SyncJournalCard({ open, onClose }: SyncJournalCardProps) {
  const [divergences, setDivergences] = useState<SyncDivergenceDto[]>([]);
  const [journal, setJournal] = useState<SyncJournalEntryDto[]>([]);
  const [busy, setBusy] = useState(false);
  const [showHistory, setShowHistory] = useState(false);

  const load = async () => {
    if (!open) return;
    setBusy(true);
    try {
      const [d, j] = await Promise.all([
        api.listSyncDivergences(),
        api.listSyncJournal(),
      ]);
      setDivergences(Array.isArray(d) ? d : []);
      setJournal(Array.isArray(j) ? j : []);
    } catch (e) {
      // surfaceless fail-soft: the sync badge still works
      console.error('SyncJournalCard load failed', e);
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    load();
  }, [open]);

  const handleResolve = async (id: number, keep: boolean) => {
    setBusy(true);
    try {
      await api.resolveSyncDivergence(id, keep);
      await load();
    } finally {
      setBusy(false);
    }
  };

  if (!open) return null;
  return (
    <div className="sync-journal-overlay" onClick={onClose}>
      <div className="sync-journal-card" onClick={(e) => e.stopPropagation()}>
        <div className="sync-journal-header">
          <span>Sync divergences</span>
          <button aria-label="close" onClick={onClose}><Icon name="x" size={14} /></button>
        </div>
        {busy && divergences.length === 0 && <div className="sync-journal-empty">loading…</div>}
        <div className="sync-journal-count">
          {divergences.length} open{divergences.length === 1 ? '' : 's'}
        </div>
        {divergences.length === 0 && !busy && (
          <div className="sync-journal-empty">No divergences waiting for repair.</div>
        )}
        <ul className="sync-journal-list">
          {divergences.map((d) => (
            <li key={d.id} className="sync-journal-item">
              <div className="sync-journal-meta">
                <span className="sync-journal-time">{new Date(d.createdAt).toLocaleString()}</span>
                <span className="sync-journal-entity">{d.entity}</span>
              </div>
              <div className="sync-journal-detail">{d.detail ?? 'Local and server versions diverged.'}</div>
              <div className="sync-journal-actions">
                <button className="secondary" onClick={() => handleResolve(d.id, true)}>
                  Use server
                </button>
                <button className="secondary" onClick={() => handleResolve(d.id, false)}>
                  Keep mine
                </button>
              </div>
            </li>
          ))}
        </ul>
        <div className="sync-journal-history">
          <button className="sync-journal-toggle" onClick={() => setShowHistory((v) => !v)}>
            <Icon name={showHistory ? 'chevron-down' : 'chevron-right'} size={12} /> History ({journal.length})
          </button>
          {showHistory && (
            <ul className="sync-journal-list muted">
              {journal.map((j) => (
                <li key={j.id} className="sync-journal-item">
                  <div className="sync-journal-meta">
                    <span className="sync-journal-time">{new Date(j.createdAt).toLocaleString()}</span>
                    <span className="sync-journal-entity">{j.kind} {j.entity}</span>
                  </div>
                  <div className="sync-journal-detail">{j.detail ?? ''}</div>
                </li>
              ))}
            </ul>
          )}
        </div>
      </div>
    </div>
  );
}
