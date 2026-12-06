import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
const core = { ...await import('@tauri-apps/api/core') };
const indexed = { ...await import('@/services/indexedDBService') };
const recording = { ...await import('@/services/recordingService') };
const storage = { ...await import('@/services/storageService') };
const language = { ...await import('@/lib/summary-language-preferences') };
const order: string[] = [];
let otherSession = false;
let rejectAck = false;
let activeSameSession = false;
let discarded = false;
const markSaved = mock(async () => { order.push('recovery-cleared'); });
const payload = { session: { session_id: 'session-A', generation: '1' }, operation_id: 'operation-A', meeting_title: 'Native complete title', folder_path: null, transcripts: [{ id: 'tail-1', text: 'Complete native tail', timestamp: '00:02' }] };
const save = mock(async () => { order.push('db-commit'); return { meeting_id: 'committed-meeting-A' }; });
const ack = mock(async (_operation: unknown, _meetingId: string | null, _failed?: boolean) => { order.push('native-ack'); if (rejectAck) throw new Error('stale_session'); });
mock.module('@tauri-apps/api/core', () => ({ ...core, invoke: async () => null }));
mock.module('@/services/indexedDBService', () => ({ ...indexed, indexedDBService: {
  getMeetingMetadata: async () => ({ title: 'Synthetic recovery', sessionKey: 'session-A' }),
  getTranscripts: async () => [{ id: 1, text: 'Synthetic recovered text', timestamp: '00:01', sequenceId: 1 }],
  markMeetingSaved: markSaved,
} }));
mock.module('@/services/storageService', () => ({ ...storage, storageService: {
  saveMeeting: save,
} }));
mock.module('@/services/recordingService', () => ({ ...recording, recordingService: { discardedSessions: async () => discarded ? ['session-A'] : [],
  snapshot: async () => activeSameSession ? { runtime_id: 'runtime-A', session: payload.session, pending_ack: null, phase: 'recording' } : ({ runtime_id: 'runtime-A', pending_ack: { kind: 'save', payload: otherSession ? { ...payload, session: { session_id: 'session-B', generation: '2' } } : payload } }),
  acknowledgeSave: ack,
} }));
mock.module('@/lib/summary-language-preferences', () => ({ ...language, applyPinnedSummaryLanguageToMeeting: async () => true }));
const { useTranscriptRecovery } = await import('@/hooks/useTranscriptRecovery');
let hook!: ReturnType<typeof useTranscriptRecovery>;
let renderer: ReactTestRenderer | undefined;
function Harness() { hook = useTranscriptRecovery(); return null; }
afterEach(async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; order.length = 0; discarded = false; otherSession = false; rejectAck = false; activeSameSession = false; markSaved.mockClear(); ack.mockClear(); save.mockClear(); });
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => core);
  mock.module('@/services/indexedDBService', () => indexed);
  mock.module('@/services/storageService', () => storage);
  mock.module('@/services/recordingService', () => recording);
  mock.module('@/lib/summary-language-preferences', () => language);
});
async function mount() { await act(async () => { renderer = create(<Harness />); }); }
test('recovery acknowledges the matching committed pending operation before cleanup', async () => {
  await mount();
  await act(async () => { expect((await hook.recoverMeeting('session-A')).success).toBe(true); });
  expect(order).toEqual(['db-commit', 'native-ack', 'recovery-cleared']);
  expect(ack.mock.calls[0]).toEqual([{ runtime_id: 'runtime-A', payload }, 'committed-meeting-A']);
});
test('rejected recovery ack preserves recovery', async () => {
  rejectAck = true;
  await mount();
  await act(async () => { await expect(hook.recoverMeeting('session-A')).rejects.toThrow('stale_session'); });
  expect(markSaved).not.toHaveBeenCalled();
});
test('recovering an older session never acknowledges another active pending session', async () => {
  otherSession = true;
  await mount();
  await act(async () => { await hook.recoverMeeting('session-A'); });
  expect(ack).not.toHaveBeenCalled();
  expect(markSaved).toHaveBeenCalledWith('session-A');
});

test('matching native pending tail wins over stale IndexedDB transcripts on first commit', async () => {
  await mount();
  await act(async () => { await hook.recoverMeeting('session-A'); });
  expect(save).toHaveBeenCalledWith('Native complete title', payload.transcripts, null, 'session-A');
});
test('same active session without pending finalization rejects before DB mutation', async () => {
  activeSameSession = true;
  await mount();
  await act(async () => { await expect(hook.recoverMeeting('session-A')).rejects.toThrow('still active or finalizing'); });
  expect(save).not.toHaveBeenCalled();
  expect(ack).not.toHaveBeenCalled();
  expect(markSaved).not.toHaveBeenCalled();
});

test('durable discard tombstone rejects old recovery before any DB save or ack', async () => {
  discarded = true;
  await act(async () => { renderer = create(<Harness />); });
  await expect(hook.recoverMeeting('session-A')).rejects.toThrow('cancelled');
  expect(save).not.toHaveBeenCalled(); expect(ack).not.toHaveBeenCalled(); expect(markSaved).not.toHaveBeenCalled();
});
