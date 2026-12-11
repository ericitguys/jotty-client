import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useAutosave } from './useAutosave';

describe('useAutosave', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it('debounces rapid edits into one save', async () => {
    const save = vi.fn(async () => {});
    const { result } = renderHook(() => useAutosave(save, 800));
    act(() => result.current.setValue({ title: 'a', content: '1' }));
    act(() => result.current.setValue({ title: 'a', content: '12' }));
    act(() => result.current.setValue({ title: 'a', content: '123' }));
    act(() => vi.advanceTimersByTime(799));
    expect(save).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    await act(async () => {});
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith({ title: 'a', content: '123' }, undefined);
  });

  it('flush commits an armed edit immediately and cancels the debounce', async () => {
    const save = vi.fn(async () => {});
    const { result } = renderHook(() => useAutosave(save, 800));
    act(() => result.current.setValue({ title: 't', content: 'x' }));
    act(() => vi.advanceTimersByTime(100));
    await act(async () => { await result.current.flush(); });
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith({ title: 't', content: 'x' }, undefined);
    // the armed debounce must NOT fire again after the flush
    act(() => vi.advanceTimersByTime(2000));
    await act(async () => {});
    expect(save).toHaveBeenCalledTimes(1);
  });

  it('flush saves the newest value even when called before React commits it', async () => {
    // Audit 2026-12-07 M4: flush cancelled the pending debounce (which carries
    // the fresh value) and saved latest.current — a ref mirrored only in the
    // commit effect. A setValue racing an explicit Save inside ONE task
    // (before React runs effects) then saved one edit STALE. The update below
    // is deliberately outside act(): no await/act boundary before flush, so
    // the effect cannot have mirrored it (intentional act warning).
    const save = vi.fn(async () => {});
    const { result } = renderHook(() => useAutosave(save, 800));
    act(() => result.current.setValue({ title: 't', content: 'v1' }));
    result.current.setValue({ title: 't', content: 'v2' });
    await act(async () => { await result.current.flush(); });
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith({ title: 't', content: 'v2' }, undefined);
    // the cancelled debounce (carrying v2) must not double-save
    act(() => vi.advanceTimersByTime(2000));
    await act(async () => {});
    expect(save).toHaveBeenCalledTimes(1);
  });
});
