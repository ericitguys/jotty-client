import { PRESETS } from '../util/recurrenceRules';

// Repeat preset submenu (CAPTUREPIP #23 task 1): ONE component shared by both
// surfaces (KanbanBoard + ChecklistView per plan Review Focus 5). Button order
// is byte-identical to the kanban-recurrence-edit menu it replaces: None, the
// 5 presets, Back. onPick receives the preset key ('none' = clear); unhandled
// errors and the remote/local write routing stay in the caller (task 3).
export default function RepeatPresetMenu({ onPick, onBack }: {
  onPick: (key: string | 'none') => void;
  onBack: () => void;
}) {
  return (
    <div className="repeat-preset-menu">
      <button onClick={() => onPick('none')}>None</button>
      {PRESETS.map((p) => (
        <button key={p.key} aria-label={p.label} onClick={() => onPick(p.key)}>{p.label}</button>
      ))}
      <button onClick={onBack}>Back</button>
    </div>
  );
}
