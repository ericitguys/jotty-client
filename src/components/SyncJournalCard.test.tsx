import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import * as api from '../api/client';
import SyncJournalCard from './SyncJournalCard';

const invoke = vi.spyOn(api, 'listSyncDivergences');
const journalSpy = vi.spyOn(api, 'listSyncJournal');
const resolveSpy = vi.spyOn(api, 'resolveSyncDivergence');

beforeEach(() => {
  invoke.mockReset();
  journalSpy.mockReset();
  resolveSpy.mockReset();
});

it('loads and shows open divergences with resolve buttons', async () => {
  invoke.mockResolvedValue([
    { id: 1, createdAt: '2026-12-11T10:00:00Z', entity: 'note', entityId: 'n1', detail: 'edit collision' },
  ]);
  journalSpy.mockResolvedValue([]);
  render(<SyncJournalCard open={true} onClose={() => {}} />);
  await waitFor(() => expect(screen.getByText(/1 open/)).toBeInTheDocument());
  expect(screen.getByText('note')).toBeInTheDocument();
  expect(screen.getByText('edit collision')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: /Use server/i })).toBeInTheDocument();
  expect(screen.getByRole('button', { name: /Keep mine/i })).toBeInTheDocument();
});

it('calls resolve and reloads when a button is clicked', async () => {
  invoke
    .mockResolvedValueOnce([{ id: 2, createdAt: '2026-12-11T10:00:00Z', entity: 'checklist', entityId: 'c1', detail: null }])
    .mockResolvedValueOnce([]);
  journalSpy.mockResolvedValue([]);
  resolveSpy.mockResolvedValue(undefined);
  render(<SyncJournalCard open={true} onClose={() => {}} />);
  await waitFor(() => screen.getByRole('button', { name: /Keep mine/i }));
  fireEvent.click(screen.getByRole('button', { name: /Keep mine/i }));
  await waitFor(() => expect(resolveSpy).toHaveBeenCalledWith(2, false));
  await waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));
});

it('toggles history list', async () => {
  invoke.mockResolvedValue([]);
  journalSpy.mockResolvedValue([
    { id: 10, createdAt: '2026-12-11T09:00:00Z', kind: 'diverged', entity: 'note', entityId: 'n2', detail: 'journal entry' },
  ]);
  render(<SyncJournalCard open={true} onClose={() => {}} />);
  await waitFor(() => screen.getByText(/History \(1\)/));
  fireEvent.click(screen.getByText(/History \(1\)/));
  await waitFor(() => expect(screen.getByText('journal entry')).toBeInTheDocument());
});

it('closes when the overlay is clicked', async () => {
  invoke.mockResolvedValue([]);
  journalSpy.mockResolvedValue([]);
  const onClose = vi.fn();
  const { container } = render(<SyncJournalCard open={true} onClose={onClose} />);
  fireEvent.click(container.querySelector('.sync-journal-overlay')!);
  expect(onClose).toHaveBeenCalled();
});
