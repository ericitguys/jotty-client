import { useEffect, useRef, useState } from 'react';

export function useAutosave<T>(save: (v: T) => Promise<void>, delayMs = 800) {
  const [value, setValue] = useState<T | null>(null);
  const [saving, setSaving] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const latest = useRef<T | null>(null);
  const saveRef = useRef(save);
  saveRef.current = save;

  useEffect(() => {
    latest.current = value;
  }, [value]);

  useEffect(() => {
    return () => {
      // flush on unmount
      if (timer.current) clearTimeout(timer.current);
      if (latest.current) void saveRef.current(latest.current);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const set = (v: T) => {
    // Mirror into latest NOW (audit 2026-12-07 M4): a flush can arrive in the
    // same task, before React commits + runs the mirror effect — the ref must
    // already carry the newest value or an explicit Save persists one stale.
    latest.current = v;
    setValue(v);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(async () => {
      setSaving(true);
      // 2026-12-12 audit (leaf-E MEDIUM): the closure used to capture `v` at
      // arm time; read the LIVE ref instead, so every flush path saves the
      // most recent value by construction.
      const toSave = latest.current;
      try { if (toSave) await saveRef.current(toSave); } finally { setSaving(false); }
    }, delayMs);
  };

  const reset = (v: T) => {
    if (timer.current) {
      // pending edit belongs to the note saveRef still points at — flush it first
      if (latest.current) void saveRef.current(latest.current);
      clearTimeout(timer.current);
    }
    timer.current = null;
    setValue(v);
    latest.current = v;
  };

  // commit an armed edit immediately (explicit Save); debounced save is cancelled
  const flush = async () => {
    if (timer.current) {
      clearTimeout(timer.current);
      timer.current = null;
    }
    if (latest.current) await saveRef.current(latest.current);
  };

  // pending = an armed autosave or a save in flight — a remote-reload gate
  // (kimi design round 2026-12-11): sync events must never yank content out
  // from under the user's hands; stale armed drafts are dropped by the push
  // guard (edit-clock vs server stamp) instead. isPending() reads the LIVE
  // timer ref (a render-time boolean would be stale at event time).
  const isPending = () => timer.current !== null || saving;

  return { value, setValue: set, reset, flush, saving, isPending };
}
