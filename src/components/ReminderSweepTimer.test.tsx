import { render, act } from '@testing-library/react';
import { describe, it, expect, vi, afterEach } from 'vitest';

const invoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...a: unknown[]) => invoke(...a) }));

const isPermissionGranted = vi.fn();
const requestPermission = vi.fn();
const sendNotification = vi.fn();
vi.mock('@tauri-apps/plugin-notification', () => ({
  isPermissionGranted: (...a: unknown[]) => isPermissionGranted(...a),
  requestPermission: (...a: unknown[]) => requestPermission(...a),
  sendNotification: (...a: unknown[]) => sendNotification(...a),
}));

import ReminderSweepTimer from './ReminderSweepTimer';

const entry = {
  itemLocalId: 'i1',
  checklistId: 'l1',
  text: 'water the plants',
  listTitle: 'Home',
  datetime: '2026-12-06T10:00:00Z',
  kanbanFamily: true,
  serverItemId: null,
};

describe('ReminderSweepTimer', () => {
  afterEach(() => { vi.useRealTimers(); invoke.mockReset(); isPermissionGranted.mockReset(); requestPermission.mockReset(); sendNotification.mockReset(); });

  it('sweeps on mount and every 60s, stops after unmount', () => {
    vi.useFakeTimers();
    invoke.mockResolvedValue([]);
    isPermissionGranted.mockResolvedValue(true);
    const view = render(<ReminderSweepTimer />);
    expect(invoke).toHaveBeenCalledWith('fire_reminders');
    invoke.mockClear();
    act(() => { vi.advanceTimersByTime(60_000); });
    expect(invoke).toHaveBeenCalledTimes(1);
    act(() => { vi.advanceTimersByTime(59_000); });
    expect(invoke).toHaveBeenCalledTimes(1);
    act(() => { vi.advanceTimersByTime(1_000); });
    expect(invoke).toHaveBeenCalledTimes(2);
    view.unmount();
    act(() => { vi.advanceTimersByTime(60_000); });
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it('posts one notification per fired entry with title + text/list body', async () => {
    vi.useFakeTimers();
    invoke.mockResolvedValue([entry]);
    isPermissionGranted.mockResolvedValue(true);
    render(<ReminderSweepTimer />);
    await act(async () => { await Promise.resolve(); });
    expect(sendNotification).toHaveBeenCalledTimes(1);
    expect(sendNotification).toHaveBeenCalledWith({
      title: 'jotty reminder',
      body: '"water the plants" (Home)',
    });
  });

  it('asks for permission when not granted, posts if granted', async () => {
    vi.useFakeTimers();
    invoke.mockResolvedValue([entry]);
    isPermissionGranted.mockResolvedValue(false);
    requestPermission.mockResolvedValue('granted');
    render(<ReminderSweepTimer />);
    await act(async () => { await Promise.resolve(); });
    expect(requestPermission).toHaveBeenCalledTimes(1);
    expect(sendNotification).toHaveBeenCalledTimes(1);
  });

  it('skips silently when permission stays denied', async () => {
    vi.useFakeTimers();
    invoke.mockResolvedValue([entry]);
    isPermissionGranted.mockResolvedValue(false);
    requestPermission.mockResolvedValue('denied');
    render(<ReminderSweepTimer />);
    await act(async () => { await Promise.resolve(); });
    expect(requestPermission).toHaveBeenCalledTimes(1);
    expect(sendNotification).not.toHaveBeenCalled();
  });

  it('empty result posts nothing', async () => {
    vi.useFakeTimers();
    invoke.mockResolvedValue([]);
    isPermissionGranted.mockResolvedValue(true);
    render(<ReminderSweepTimer />);
    await act(async () => { await Promise.resolve(); });
    expect(isPermissionGranted).not.toHaveBeenCalled();
    expect(sendNotification).not.toHaveBeenCalled();
  });

  it('a rejected invoke is swallowed (no unhandled rejection)', async () => {
    vi.useFakeTimers();
    invoke.mockRejectedValue('invoke failed');
    render(<ReminderSweepTimer />);
    await act(async () => { await Promise.resolve(); });
    expect(sendNotification).not.toHaveBeenCalled();
  });
});
