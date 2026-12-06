import React from 'react';
import { afterAll, expect, mock, test } from 'bun:test';
import { act, create } from 'react-test-renderer';
const events = { ...await import('@tauri-apps/api/event') };
const core = { ...await import('@tauri-apps/api/core') };
const recording = { ...await import('@/services/recordingService') };
const transcripts = { ...await import('@/services/transcriptService') };
const indexed = { ...await import('@/services/indexedDBService') };
const state = { ...await import('@/contexts/RecordingStateContext') };
const previousStorage = globalThis.sessionStorage;
const storage = new Map<string, string>();
Object.assign(globalThis, { sessionStorage: {
  getItem: (key: string) => storage.get(key) ?? null,
  setItem: (key: string, value: string) => storage.set(key, value),
  removeItem: (key: string) => storage.delete(key),
} });
let started: ((payload?: { session?: { session_id: string; generation: string } }) => Promise<void>) | undefined;
let snapshotOverride: any;
let subscriptionGate: Promise<void> | undefined;
let nativeEvent: ((event: { payload: any }) => void) | undefined;
let transcriptUpdate: ((update: any) => void) | undefined;
let sessionKey = 'session-A';
const rows = new Map<string, any>();
let completeMark!: () => void;
mock.module('@tauri-apps/api/event', () => ({ ...events, listen: async (_name: string, callback: any) => { nativeEvent = callback; if (subscriptionGate) await subscriptionGate; return () => {}; } }));
mock.module('@tauri-apps/api/core', () => ({ ...core, invoke: async () => null }));
mock.module('@/contexts/RecordingStateContext', () => ({ ...state, useRecordingState: () => ({ isRecording: false }) }));
mock.module('@/services/recordingService', () => ({ ...recording, recordingService: {
  snapshot: async () => snapshotOverride ?? ({ session: { session_id: sessionKey } }),
  onRecordingStarted: async (callback: (payload?: any) => Promise<void>) => { started = callback; return () => {}; },
  onRecordingStopped: async () => () => {}, getRecordingMeetingName: async () => 'Synthetic recovery',
} }));
mock.module('@/services/transcriptService', () => ({ ...transcripts, transcriptService: {
  onTranscriptUpdate: async (callback: any) => { transcriptUpdate = callback; return () => {}; },
} }));
mock.module('@/services/indexedDBService', () => ({ ...indexed, indexedDBService: {
  init: async () => {}, saveMeetingMetadata: async (row: any) => { rows.set(row.meetingId, row); },
  getMeetingMetadata: async (id: string) => rows.get(id),
  markMeetingSaved: async (id: string) => { await new Promise<void>(resolve => { completeMark = resolve; }); rows.get(id).savedToSQLite = true; },
} }));
const { TranscriptProvider, useTranscripts } = await import('@/contexts/TranscriptContext');
let context!: ReturnType<typeof useTranscripts>;
function Harness() { context = useTranscripts(); return null; }
afterAll(() => {
  Object.assign(globalThis, { sessionStorage: previousStorage });
  mock.module('@tauri-apps/api/core', () => core);
  mock.module('@tauri-apps/api/event', () => events);
  mock.module('@/contexts/RecordingStateContext', () => state);
  mock.module('@/services/recordingService', () => recording);
  mock.module('@/services/transcriptService', () => transcripts);
  mock.module('@/services/indexedDBService', () => indexed);
});
test('real TranscriptProvider marks A saved while preserving B recovery identity and row', async () => {
  let renderer!: ReturnType<typeof create>;
  try {
    await act(async () => { renderer = create(<TranscriptProvider><Harness /></TranscriptProvider>); });
    await act(async () => { await started!(); });
    expect(context.currentMeetingId).toBe('session-A');
    let marking!: Promise<void>;
    await act(async () => { marking = context.markMeetingAsSaved('session-A'); await Promise.resolve(); });
    sessionKey = 'session-B';
    await act(async () => { await started!(); });
    await act(async () => { completeMark(); await marking; });
    expect(rows.get('session-A').savedToSQLite).toBe(true);
    expect(rows.get('session-B').savedToSQLite).toBe(false);
    expect(context.currentMeetingId).toBe('session-B');
    expect(storage.get('indexeddb_current_meeting_id')).toBe('session-B');
  } finally { if (renderer) await act(async () => renderer.unmount()); }
});

test('delayed v1 start after Discarded cannot mint an unfenced legacy recovery row', async () => {
  rows.clear();
  let renderer!: ReturnType<typeof create>;
  try {
    await act(async () => { renderer = create(<TranscriptProvider><Harness /></TranscriptProvider>); });
    let finish!: (value: any) => void;
    snapshotOverride = new Promise(resolve => { finish = resolve; });
    let delayed!: Promise<void>;
    await act(async () => { delayed = started!({ session: { session_id: 'session-A', generation: '1' } }); });
    await act(async () => { finish({ version: 1, phase: 'idle', session: null, last_outcome: { outcome: 'discarded', session: { session_id: 'session-A', generation: '1' } } }); await delayed; });
    expect(rows.size).toBe(0); expect(context.currentMeetingId).toBeNull();
    snapshotOverride = { version: 1, phase: 'recording', session: { session_id: 'session-B', generation: '2' } };
    await act(async () => { await started!({ session: { session_id: 'session-A', generation: '1' } }); });
    expect(rows.size).toBe(0);
  } finally { snapshotOverride = undefined; await act(async () => renderer.unmount()); }
});
test('old cleanup outcome and late transcript events preserve the next session', async () => {
  rows.clear(); let renderer!: ReturnType<typeof create>;
  try {
    sessionKey = 'session-B';
    await act(async () => { renderer = create(<TranscriptProvider><Harness /></TranscriptProvider>); });
    await act(async () => { await started!(); });
    await act(async () => { nativeEvent!({ payload: { last_outcome: { outcome: 'discarded', session: { session_id: 'session-A', generation: '1' } } } }); });
    await act(async () => { transcriptUpdate!({ session_key: 'session-A', text: 'cancelled synthetic text', sequence_id: 1, timestamp: '00:01' }); });
    expect(context.currentMeetingId).toBe('session-B'); expect(context.transcripts).toEqual([]);
    expect(rows.has('session-B')).toBe(true);
  } finally { await act(async () => renderer.unmount()); }
});

test('cleanup snapshot after delayed subscription clears a missed completed session', async () => {
  rows.clear(); let renderer!: ReturnType<typeof create>; let ready!: () => void;
  subscriptionGate = new Promise(resolve => { ready = resolve; });
  sessionKey = 'session-A';
  snapshotOverride = { version: 1, phase: 'recording', session: { session_id: 'session-A', generation: '1' } };
  try {
    await act(async () => { renderer = create(<TranscriptProvider><Harness /></TranscriptProvider>); });
    await act(async () => { await started!({ session: { session_id: 'session-A', generation: '1' } }); });
    expect(context.currentMeetingId).toBe('session-A');
    snapshotOverride = { version: 1, phase: 'idle', session: null,
      last_outcome: { outcome: 'discarded', session: { session_id: 'session-A', generation: '1' } } };
    await act(async () => { ready(); await Promise.resolve(); });
    expect(context.currentMeetingId).toBeNull(); expect(context.transcripts).toEqual([]);
  } finally { ready(); subscriptionGate = undefined; snapshotOverride = undefined; if(renderer) await act(async () => renderer.unmount()); }
});
