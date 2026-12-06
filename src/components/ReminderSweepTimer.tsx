import { useEffect } from 'react';
import { fireReminders } from '../api/client';
import { isPermissionGranted, requestPermission, sendNotification } from '@tauri-apps/plugin-notification';

// Mirrors RecurrenceSweepTimer: immediate sweep on mount + 60s interval,
// cleared on unmount. Each fired reminder posts one OS notification behind a
// permission guard; rejected invokes are swallowed (no unhandled rejection).
export default function ReminderSweepTimer() {
  useEffect(() => {
    const sweep = () => {
      void Promise.resolve(fireReminders())
        .then(async (fired) => {
          if (!fired.length) return;
          let granted = await isPermissionGranted();
          if (!granted) {
            granted = (await requestPermission()) === 'granted';
          }
          if (!granted) return;
          for (const r of fired) {
            sendNotification({ title: 'jotty reminder', body: `"${r.text}" (${r.listTitle})` });
          }
        })
        .catch(() => {});
    };
    sweep();
    const t = setInterval(sweep, 60_000);
    return () => { clearInterval(t); };
  }, []);
  return null;
}
