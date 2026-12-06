import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

export interface RecordingHotkeyBindings { start: string | null; stop: string | null }
export interface RecordingHotkeyStatus { bindings: RecordingHotkeyBindings; supported: boolean; registered: boolean; error: string | null }
export const hotkeyBindings = (start: string, stop: string): RecordingHotkeyBindings => ({ start: start.trim() || null, stop: stop.trim() || null });

export function RecordingHotkeys() {
  const [status, setStatus] = useState<RecordingHotkeyStatus | null>(null);
  const [start, setStart] = useState('');
  const [stop, setStop] = useState('');
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const accept = (next: RecordingHotkeyStatus) => {
    setStatus(next); setStart(next.bindings.start ?? ''); setStop(next.bindings.stop ?? ''); setError(next.error);
  };
  const alive = useRef(true);
  const revision = useRef(0);
  const reload = useCallback(async () => {
    const request = ++revision.current;
    setBusy(true); setSaved(false);
    try {
      const next = await invoke<RecordingHotkeyStatus>('get_recording_hotkeys');
      if (alive.current && request === revision.current) accept(next);
    } catch (reason) { if (alive.current && request === revision.current) setError(String(reason)); }
    finally { if (alive.current) setBusy(false); }
  }, []);
  useEffect(() => {
    alive.current = true;
    let unlisten: (() => void) | undefined;
    void listen<RecordingHotkeyStatus>('recording-hotkeys-status', event => {
      if (alive.current) {
        ++revision.current;
        setStatus(event.payload); setError(event.payload.error); setSaved(false);
      }
    }).then(stopListening => { if (alive.current) unlisten = stopListening; else stopListening(); })
      .catch(reason => { if (alive.current) setError(String(reason)); });
    void reload();
    return () => { alive.current = false; ++revision.current; unlisten?.(); };
  }, [reload]);
  const apply = async (bindings: RecordingHotkeyBindings) => {
    setBusy(true); setSaved(false); setError(null);
    try { accept(await invoke<RecordingHotkeyStatus>('set_recording_hotkeys', { bindings })); setSaved(true); }
    catch (reason) { setError(String(reason)); }
    finally { setBusy(false); }
  };
  const disabled = busy || !status?.supported;
  return <section className="space-y-3 p-4 border rounded-lg" aria-labelledby="recording-hotkeys-title">
    <h4 id="recording-hotkeys-title" className="font-medium">Global recording shortcuts</h4>
    <p className="text-sm text-gray-600">Windows shortcuts work while Meetily is running, including when minimized and passive detection is off. Use Ctrl, Alt, Shift or Win with A–Z, 0–9 or F1–F24, for example Ctrl+Alt+R. Leave blank to unassign.</p>
    <div>
      <label htmlFor="recording-hotkey-start" className="block text-sm">Start automatic recording</label>
      <input id="recording-hotkey-start" value={start} disabled={disabled} onChange={event => { setStart(event.target.value); setSaved(false); }} className="border rounded px-2 py-1" autoComplete="off" spellCheck={false} />
    </div>
    <div>
      <label htmlFor="recording-hotkey-stop" className="block text-sm">Stop and save recording</label>
      <input id="recording-hotkey-stop" value={stop} disabled={disabled} onChange={event => { setStop(event.target.value); setSaved(false); }} className="border rounded px-2 py-1" autoComplete="off" spellCheck={false} />
    </div>
    <div className="flex gap-2">
      <button type="button" disabled={disabled} onClick={() => void apply(hotkeyBindings(start, stop))} className="border rounded px-3 py-1 disabled:opacity-50">Apply shortcuts</button>
      <button type="button" disabled={busy} onClick={() => void reload()} className="border rounded px-3 py-1 disabled:opacity-50">Reload shortcuts</button>
      <button type="button" disabled={disabled} onClick={() => void apply({ start: null, stop: null })} className="border rounded px-3 py-1 disabled:opacity-50">Clear shortcuts</button>
    </div>
    {error && <p role="alert" className="text-sm text-red-700">{error}</p>}
    <p role="status" aria-live="polite" className="text-sm text-gray-600">{busy ? 'Loading or applying shortcuts…' : saved ? 'Shortcuts saved' : status && !status.supported ? 'Global recording shortcuts are available on Windows only.' : status ? `${status.registered ? 'Active' : 'Configured (not active)'} assignments: Start ${status.bindings.start ?? 'unassigned'}; Stop ${status.bindings.stop ?? 'unassigned'}.` : 'Shortcuts could not be loaded.'}</p>
  </section>;
}
