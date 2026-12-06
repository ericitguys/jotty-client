// Shared recurrence rule map (CAPTUREPIP #23 task 1). Preset RRULEs are
// BYTE-VERBATIM from the rust engine (db/recurrence.rs); keys match Preset::key.
// This becomes the single source for both the Repeat picker and the kanban
// chip label (replaces KanbanBoard's local RECURRENCE_LABELS in task 2).
// labelForR returning undefined = unrecognized rrule → callers render 'Repeat'.

export interface Preset {
  key: string;
  label: string;
  rrule: string;
}

export const PRESETS: Preset[] = [
  { key: 'daily', label: 'Daily', rrule: 'FREQ=DAILY;INTERVAL=1' },
  { key: 'weekly', label: 'Weekly', rrule: 'FREQ=WEEKLY;INTERVAL=1' },
  { key: 'biweekly', label: 'Bi-weekly', rrule: 'FREQ=WEEKLY;INTERVAL=2' },
  { key: 'monthly', label: 'Monthly', rrule: 'FREQ=MONTHLY;INTERVAL=1' },
  { key: 'yearly', label: 'Yearly', rrule: 'FREQ=YEARLY;INTERVAL=1' },
];

export function labelForR(rule: string): string | undefined {
  return PRESETS.find((p) => p.rrule === rule)?.label;
}

export function presetRule(key: string): string | undefined {
  return PRESETS.find((p) => p.key === key)?.rrule;
}
