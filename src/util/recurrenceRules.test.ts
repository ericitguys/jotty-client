import { describe, expect, it } from 'vitest';
import { PRESETS, labelForR, presetRule } from './recurrenceRules';

// Task 1 Step 1 (CAPTUREPIP #23): the rule map is the byte-verbatim contract
// with the rust engine (db/recurrence.rs) — rrule strings and preset keys are
// asserted exactly, a drift here is a broken picker.
describe('recurrenceRules', () => {
  it('has 5 presets with the exact key/label pairs', () => {
    expect(PRESETS.map((p) => p.key)).toEqual([
      'daily', 'weekly', 'biweekly', 'monthly', 'yearly',
    ]);
    expect(PRESETS.map((p) => p.label)).toEqual([
      'Daily', 'Weekly', 'Bi-weekly', 'Monthly', 'Yearly',
    ]);
  });

  it('maps known rrules to labels and unrecognized rrules to undefined', () => {
    expect(labelForR('FREQ=WEEKLY;INTERVAL=2')).toBe('Bi-weekly');
    expect(labelForR('FREQ=HOURLY;INTERVAL=1')).toBeUndefined();
  });

  it('maps preset keys to rrules and unknown keys to undefined', () => {
    expect(presetRule('biweekly')).toBe('FREQ=WEEKLY;INTERVAL=2');
    expect(presetRule('daily')).toBe('FREQ=DAILY;INTERVAL=1');
    expect(presetRule('none')).toBeUndefined();
  });
});
