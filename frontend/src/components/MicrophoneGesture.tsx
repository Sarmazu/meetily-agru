import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Switch } from '@/components/ui/switch';

export interface MicrophoneGestureStatus {
  enabled: boolean;
  supported: boolean;
  observing: boolean;
  endpoint_generation: string;
  error: string | null;
}

export function MicrophoneGesture() {
  const [status, setStatus] = useState<MicrophoneGestureStatus | null>(null);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(false);
  const revision = useRef(0);
  const stop = useRef<(() => void) | undefined>();
  const reload = useCallback(async () => {
    setBusy(true); setError(null);
    try {
      // Subscribe before snapshot so updates cannot be lost while the panel loads.
      if (!stop.current) {
        const unlisten = await listen<MicrophoneGestureStatus>('microphone-gesture-status', event => {
          if (alive.current) { ++revision.current; setStatus(event.payload); }
        });
        if (!alive.current) { unlisten(); return; }
        stop.current = unlisten;
      }
      const expected = ++revision.current;
      const next = await invoke<MicrophoneGestureStatus>('get_microphone_gesture');
      if (alive.current && expected === revision.current) { setStatus(next); }
    } catch (reason) { if (alive.current) setError(String(reason)); }
    finally { if (alive.current) setBusy(false); }
  }, []);
  useEffect(() => {
    alive.current = true;
    void reload();
    return () => { alive.current = false; ++revision.current; stop.current?.(); stop.current = undefined; };
  }, [reload]);
  const apply = async (enabled: boolean) => {
    const expected = ++revision.current;
    setBusy(true); setError(null);
    try {
      const next = await invoke<MicrophoneGestureStatus>('set_microphone_gesture', { enabled });
      if (alive.current && expected === revision.current) { setStatus(next); }
    } catch (reason) { if (alive.current) setError(String(reason)); }
    finally { if (alive.current) setBusy(false); }
  };
  return <section className="space-y-2 p-4 border rounded-lg" aria-labelledby="microphone-gesture-title">
    <div className="flex items-center justify-between gap-4">
      <label id="microphone-gesture-title" htmlFor="microphone-gesture-enabled" className="font-medium">Start recording with microphone mute / unmute</label>
      <Switch id="microphone-gesture-enabled" checked={status?.enabled ?? false} disabled={busy || !status?.supported}
        onCheckedChange={enabled => void apply(enabled)} />
    </div>
    <p className="text-sm text-gray-600">While Meetily is running, mute your selected microphone in Windows, then unmute within 1.5 seconds to start automatic recording. Works while minimized and when passive detection is off. Hardware mute needs to report its state to Windows.</p>
    <button type="button" disabled={busy} onClick={() => void reload()} className="border rounded px-3 py-1 disabled:opacity-50">Reload microphone gesture</button>
    {(error ?? status?.error) && <p role="alert" className="text-sm text-red-700">{error ?? status?.error}</p>}
    <p role="status" aria-live="polite" className="text-sm text-gray-600">{busy ? 'Loading or saving microphone gesture…'
      : !status ? 'Microphone gesture could not be loaded.'
      : !status.supported ? 'Microphone gestures are available on Windows only.'
      : !status.enabled ? 'Microphone gesture is off.'
      : status.observing ? 'Microphone gesture is on. Recording starts after the microphone has been stable for 2 seconds.'
      : 'Microphone gesture is enabled but observation is unavailable.'}</p>
  </section>;
}
