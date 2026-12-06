import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';

type Mode = 'off' | 'offer' | 'auto';
type Application = { name: string; path: string; source: 'running' | 'start-menu' | 'manual' };
type Preferences = { mode: Mode; application: Application | null };
const key = 'meetingAutoRecordPreferences';
const initial: Preferences = { mode: 'off', application: null };

export function AutoRecordSettings() {
  const [preferences, setPreferences] = useState(initial);
  const [apps, setApps] = useState<Application[]>([]);
  const [search, setSearch] = useState('');
  const [manual, setManual] = useState('');
  const [windows, setWindows] = useState(false);
  const [loading, setLoading] = useState(true);
  const [discoveryError, setDiscoveryError] = useState(false);
  const [partial, setPartial] = useState(false);
  const [storageError, setStorageError] = useState(false);

  useEffect(() => {
    if (!/Windows/i.test(navigator.userAgent)) return;
    setWindows(true);
    try {
      const stored = JSON.parse(localStorage.getItem(key) ?? 'null');
      if (stored && (stored.mode === 'off' || stored.mode === 'offer' || stored.mode === 'auto')) {
        const app = stored.application;
        setPreferences({
          mode: stored.mode,
          application: app && typeof app.name === 'string' && typeof app.path === 'string' &&
            ['running', 'start-menu', 'manual'].includes(app.source) ? app : null,
        });
      }
    } catch {
      setStorageError(true);
    }

    let active = true;
    void invoke<{ apps: Application[]; partial: boolean }>('list_autorecord_apps')
      .then(result => { if (active) { setApps(result.apps); setPartial(result.partial); } })
      .catch(() => { if (active) setDiscoveryError(true); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, []);

  function save(next: Preferences) {
    try {
      localStorage.setItem(key, JSON.stringify(next));
      setPreferences(next);
      setStorageError(false);
    } catch {
      setStorageError(true);
    }
  }

  if (!windows) return null;
  const query = search.trim().toLowerCase();
  const filtered = apps.filter(app => app.name.toLowerCase().includes(query));
  const manualPath = manual.trim();
  const validManual = /^(?:[a-z]:\\|\\\\[^\\]+\\[^\\]+\\).+\.exe$/i.test(manualPath) &&
    !/[<>:"/|?*\u0000-\u001f]/.test(manualPath.replace(/^[a-z]:/i, ''));

  return (
    <section className="space-y-3 rounded-lg border p-4" aria-labelledby="meeting-autorecord-title">
      <h4 id="meeting-autorecord-title" className="font-medium">Meeting auto-recording</h4>
      <label className="block">
        Mode
        <select className="ml-2 rounded border p-1" value={preferences.mode}
          onChange={event => save({ ...preferences, mode: event.target.value as Mode })}>
          <option value="off">Off</option>
          <option value="offer">Offer to record</option>
          <option value="auto">Record automatically</option>
        </select>
      </label>
      <p className="text-sm text-gray-600">
        Offer can suggest recording when the selected Zoom Desktop meeting window becomes active. Auto is unavailable. Configured shortcuts remain available.
      </p>
      <label className="block">
        Find an application
        <input className="ml-2 rounded border p-1" value={search} onChange={event => setSearch(event.target.value)} />
      </label>
      <div className="flex flex-wrap gap-2">
        {['Zoom', 'Teams', 'Telegram', 'Chrome', 'Comet'].map(name => (
          <button className="rounded border px-2" key={name} type="button" onClick={() => setSearch(name)}>{name}</button>
        ))}
      </div>
      {partial && <p role="status">Some Start menu applications could not be listed.</p>}
      {loading ? <p role="status">Looking for applications…</p> :
        discoveryError ? <p role="status">Could not list applications. You can enter an executable path below.</p> :
        filtered.length === 0 ? <p role="status">No matching applications.</p> :
        <ul className="max-h-48 overflow-y-auto">
          {filtered.map(app => (
            <li key={app.source + ':' + app.path}>
              <button type="button" className="w-full truncate rounded p-1 text-left hover:bg-gray-100"
                title={app.path} onClick={() => save({ ...preferences, application: app })}
                aria-pressed={preferences.application?.path === app.path && preferences.application.source === app.source}>
                {app.name} ({app.source === 'running' ? 'Running' : 'Start menu'})
              </button>
            </li>
          ))}
        </ul>}
      <label className="block">
        Executable path
        <input className="ml-2 rounded border p-1" value={manual}
          placeholder={'C:\\…\\app.exe'} onChange={event => setManual(event.target.value)} />
      </label>
      <button type="button" className="rounded border px-2 disabled:opacity-50" disabled={!validManual}
        onClick={() => save({ ...preferences, application: {
          name: manualPath.split('\\').pop() ?? manualPath, path: manualPath, source: 'manual',
        } })}>Select executable</button>
      {preferences.application && (
        <p className="break-all text-sm">Selected: {preferences.application.name}{' '}
          <button type="button" className="underline" onClick={() => save({ ...preferences, application: null })}>Clear</button>
        </p>
      )}
      {storageError && <p role="alert">Could not access auto-recording preferences.</p>}
    </section>
  );
}
