import { describe, expect, it, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import RepeatPresetMenu from './RepeatPresetMenu';

// Task 1 Step 2 (CAPTUREPIP #23): menu button order is byte-identical to
// KanbanBoard's kanban-recurrence-edit (None | presets | Back), each button
// carries aria-label = its label text, and picking routes the preset KEY.
describe('RepeatPresetMenu', () => {
  it('renders None, the 5 preset labels, and Back', () => {
    render(<RepeatPresetMenu onPick={() => {}} onBack={() => {}} />);
    for (const label of ['None', 'Daily', 'Weekly', 'Bi-weekly', 'Monthly', 'Yearly', 'Back']) {
      expect(screen.getByRole('button', { name: label })).toBeTruthy();
    }
  });

  it('emits onPick(none) once when None is clicked', () => {
    const onPick = vi.fn();
    render(<RepeatPresetMenu onPick={onPick} onBack={() => {}} />);
    fireEvent.click(screen.getByRole('button', { name: 'None' }));
    expect(onPick).toHaveBeenCalledTimes(1);
    expect(onPick).toHaveBeenCalledWith('none');
  });

  it('emits onPick(biweekly) when Bi-weekly is clicked', () => {
    const onPick = vi.fn();
    render(<RepeatPresetMenu onPick={onPick} onBack={() => {}} />);
    fireEvent.click(screen.getByRole('button', { name: 'Bi-weekly' }));
    expect(onPick).toHaveBeenCalledTimes(1);
    expect(onPick).toHaveBeenCalledWith('biweekly');
  });

  it('emits onBack once and does not pick when Back is clicked', () => {
    const onPick = vi.fn();
    const onBack = vi.fn();
    render(<RepeatPresetMenu onPick={onPick} onBack={onBack} />);
    fireEvent.click(screen.getByRole('button', { name: 'Bi-weekly' }));
    fireEvent.click(screen.getByRole('button', { name: 'Back' }));
    expect(onBack).toHaveBeenCalledTimes(1);
    expect(onPick).toHaveBeenCalledTimes(1);
  });
});
