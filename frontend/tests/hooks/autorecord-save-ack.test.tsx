import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
const originalCore = { ...await import('@tauri-apps/api/core') };
const originalEvents = { ...await import('@tauri-apps/api/event') };
const originalTranscripts = { ...await import('@/contexts/TranscriptContext') };
const originalSidebar = { ...await import('@/components/Sidebar/SidebarProvider') };
const originalState = { ...await import('@/contexts/RecordingStateContext') };
const originalNavigation = { ...await import('next/navigation') };
const originalStorage = { ...await import('@/services/storageService') };
const originalRecording = { ...await import('@/services/recordingService') };
const originalLanguage = { ...await import('@/lib/summary-language-preferences') };
const originalAnalytics = { ...await import('@/lib/analytics') };
const originalToast = { ...await import('sonner') };
const originalTranscriptService = { ...await import('@/services/transcriptService') };
const setStatus = mock(() => {});
const clear = mock(() => {});
const save = mock(async () => {
  order.push('db-save');
  if (saveFailure) throw new Error('synthetic commit failure');
  await new Promise<void>(resolve => { finishCommit = resolve; });
  order.push('db-committed');
  return { meeting_id: 'synthetic-meeting' };
});
const flush = mock(() => {});
let active = false;
let saveFailure = false;
let ackFailure = false;
let finishCommit: (() => void) | undefined;
const order: string[] = [];
const markSaved = mock(async () => { order.push('recovery-cleared'); });
const acknowledge = mock(async (_operation: unknown, _id: string | null, failed?: boolean) => {
  order.push(failed ? 'failure-ack' : 'commit-ack');
  if (ackFailure && !failed) throw new Error('stale_session');
  if (!failed) snapshot = { version: 1, runtime_id: operation.runtime_id, session: null, last_outcome: { outcome: 'saved', session: operation.payload.session } };
});
const success = mock(() => {});
const info = mock(() => {});
const push = mock(() => {});
const setActive = mock(() => {});
let resolveLanguage: (() => void) | undefined;
let waitForLanguage = false;
const originalTimer = globalThis.setTimeout;
let completionTimer: (() => Promise<void>) | undefined;
const removed: string[] = [];
mock.module('@/lib/analytics', () => ({ ...originalAnalytics, default: {
  getMeetingsCountToday: async () => 0, trackMeetingCompleted: async () => {},
  updateMeetingCount: async () => {}, trackPageView: () => {},
} }));
let snapshot: any;
let snapshotOverride: any;
let nativeActive = false;
mock.module('@/services/recordingService', () => ({ ...originalRecording, recordingService: { discardedSessions: async () => [], snapshot: async () => snapshotOverride ?? snapshot ?? { version: 1, runtime_id: operation.runtime_id, pending_ack: { kind: 'save', payload: operation.payload }, session: operation.payload.session }, acknowledgeSave: acknowledge } }));
mock.module('@/lib/summary-language-preferences', () => ({ ...originalLanguage, applyPinnedSummaryLanguageToMeeting: async () => { if (waitForLanguage) await new Promise<void>(resolve => { resolveLanguage = resolve; }); return true; } }));
mock.module('sonner', () => ({ ...originalToast, toast: { success, info, error: mock(() => {}), warning: mock(() => {}) } }));
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke: async () => nativeActive || active }));
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents, listen: async () => () => {} }));
mock.module('@/contexts/TranscriptContext', () => ({ ...originalTranscripts, useTranscripts: () => ({
  transcriptsRef: { current: [{ text: 'preserved synthetic transcript' }] }, flushBuffer: flush, clearTranscripts: clear,
  meetingTitle: 'synthetic', markMeetingAsSaved: markSaved,
}) }));
mock.module('@/components/Sidebar/SidebarProvider', () => ({ ...originalSidebar, useSidebar: () => ({ meetings: [], refetchMeetings: mock(() => {}), setCurrentMeeting: mock(() => {}), setMeetings: mock(() => {}), setIsMeetingActive: setActive }) }));
mock.module('@/contexts/RecordingStateContext', () => ({ ...originalState, useRecordingState: () => ({ status: 'stopping', setStatus, isStopping: false, isProcessing: false, isSaving: false }) }));
mock.module('next/navigation', () => ({ ...originalNavigation, useRouter: () => ({ push }) }));
mock.module('@/services/storageService', () => ({ ...originalStorage, storageService: { saveMeeting: save } }));
mock.module('@/services/transcriptService', () => ({ ...originalTranscriptService, transcriptService: {
  ...originalTranscriptService.transcriptService,
  getTranscriptionStatus: async () => { throw new Error('synthetic status failure'); },
} }));
const previousWindow = globalThis.window;
const previousStorage = globalThis.sessionStorage;
Object.assign(globalThis, { sessionStorage: { getItem: () => 'newer-session', removeItem: (key: string) => { removed.push(key); } } });
Object.assign(globalThis, { window: {} });
const { useRecordingStop } = await import('../../src/hooks/useRecordingStop');
let hook: ReturnType<typeof useRecordingStop>;
let renderer: ReactTestRenderer | undefined;
function Harness() { hook = useRecordingStop(() => {}, () => {}); return null; }
afterEach(async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; clear.mockClear(); save.mockClear(); flush.mockClear(); setStatus.mockClear(); active = false; saveFailure = false; ackFailure = false; finishCommit = undefined; order.length = 0; acknowledge.mockClear(); markSaved.mockClear(); success.mockClear(); info.mockClear(); push.mockClear(); setActive.mockClear(); removed.length = 0; waitForLanguage = false; resolveLanguage = undefined; completionTimer = undefined; snapshot = undefined; snapshotOverride = undefined; nativeActive = false; Object.assign(globalThis, { setTimeout: originalTimer }); });
afterAll(() => {
  Object.assign(globalThis, { window: previousWindow, sessionStorage: previousStorage, setTimeout: originalTimer });
  mock.module('@/lib/analytics', () => originalAnalytics);
  mock.module('@/services/recordingService', () => originalRecording);
  mock.module('@/lib/summary-language-preferences', () => originalLanguage);
  mock.module('sonner', () => originalToast);
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('@tauri-apps/api/event', () => originalEvents);
  mock.module('@/contexts/TranscriptContext', () => originalTranscripts);
  mock.module('@/components/Sidebar/SidebarProvider', () => originalSidebar);
  mock.module('@/contexts/RecordingStateContext', () => originalState);
  mock.module('next/navigation', () => originalNavigation);
  mock.module('@/services/storageService', () => originalStorage);
  mock.module('@/services/transcriptService', () => originalTranscriptService);
});
const operation: import('@/services/recordingService').SaveOperation = {
  runtime_id: 'runtime-synthetic', payload: {
    session: { session_id: 'session-synthetic', generation: '3' }, operation_id: 'operation-synthetic',
    native_saved: true, artifact_ref: 'session-synthetic', transcript_ref: 'session-synthetic',
    meeting_title: 'Durable synthetic title', folder_path: 'synthetic-folder',
    transcripts: [{ id: 'durable-segment', text: 'Durable synthetic transcript', timestamp: '00:01' }],
  },
};
async function mount() { await act(async () => { renderer = create(<Harness />); }); }
test('committed DB save precedes correlated ack; pending commit cannot complete or clear recovery', async () => {
  // Ack rejection stops before navigation/analytics timers and proves the commit boundary.
  ackFailure = true;
  await mount();
  let processing!: Promise<void>;
  await act(async () => { processing = hook.handleRecordingStop(true, operation); await Promise.resolve(); });
  expect(save).toHaveBeenCalledWith('Durable synthetic title', operation.payload.transcripts, 'synthetic-folder', 'session-synthetic');
  expect(acknowledge).not.toHaveBeenCalled();
  expect(markSaved).not.toHaveBeenCalled();
  expect(success).not.toHaveBeenCalled();
  await act(async () => { finishCommit!(); await processing; });
  expect(order).toEqual(['db-save', 'db-committed', 'commit-ack', 'failure-ack']);
  expect(acknowledge.mock.calls[0]).toEqual([operation, 'synthetic-meeting']);
  expect(markSaved).not.toHaveBeenCalled();
  expect(success).not.toHaveBeenCalled();
  expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'completed')).toBe(false);
});
test('DB failure retains recovery and reports retryable failure for the exact operation', async () => {
  saveFailure = true;
  await mount();
  await act(async () => { await hook.handleRecordingStop(true, operation); });
  expect(acknowledge.mock.calls).toEqual([[operation, null, true]]);
  expect(markSaved).not.toHaveBeenCalled();
  expect(clear).not.toHaveBeenCalled();
  expect(success).not.toHaveBeenCalled();
});
test('empty terminal snapshot explains outcome without DB save, fake ack, or Saved', async () => {
  snapshot = { version: 1, pending_ack: null, last_outcome: { outcome: 'empty', session: operation.payload.session } };
  await mount();
  await act(async () => { await hook.handleRecordingStop(true); });
  expect(save).not.toHaveBeenCalled();
  expect(acknowledge).not.toHaveBeenCalled();
  expect(markSaved).not.toHaveBeenCalled();
  expect(success).not.toHaveBeenCalled();
  expect(info).toHaveBeenCalledTimes(1);
  expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'idle')).toBe(true);
});

for (const newSessionTiming of ['during-summary', 'before-timer'] as const) {
  test(`successful ack cannot clear or navigate a newer session (${newSessionTiming})`, async () => {
    snapshot = undefined;
    waitForLanguage = true;
    Object.assign(globalThis, { setTimeout: (callback: () => Promise<void>, delay: number) => {
      if (delay === 2000) { completionTimer = callback; return 1; }
      return originalTimer(callback, delay);
    } });
    await mount();
    let processing!: Promise<void>;
    await act(async () => { processing = hook.handleRecordingStop(true, operation); await Promise.resolve(); });
    await act(async () => { finishCommit!(); await Promise.resolve(); });
    expect(acknowledge.mock.calls[0]).toEqual([operation, 'synthetic-meeting']);
    expect(markSaved).not.toHaveBeenCalled();
    const newer = { version: 1, runtime_id: operation.runtime_id,
      session: { session_id: 'newer-session', generation: '4' }, last_outcome: null };
    if (newSessionTiming === 'during-summary') snapshot = newer;
    await act(async () => { resolveLanguage!(); await processing; });
    expect(markSaved).toHaveBeenCalledWith('session-synthetic');
    expect(success).toHaveBeenCalledTimes(1);
    if (newSessionTiming === 'during-summary') {
      expect(removed).toEqual([]);
      expect(setActive).not.toHaveBeenCalled();
      expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'completed')).toBe(false);
    }
    snapshot = newer;
    setStatus.mockClear();
    await act(async () => { await completionTimer!(); });
    expect(clear).not.toHaveBeenCalled();
    expect(push).not.toHaveBeenCalled();
    expect(setStatus).not.toHaveBeenCalled();
  });
}

test('two hook instances coalesce one positive operation save, ack, and success toast', async () => {
  Object.assign(globalThis, { setTimeout: (callback: () => Promise<void>, delay: number) => {
    if (delay === 2000) { completionTimer = callback; return 1; }
    return originalTimer(callback, delay);
  } });
  let second!: ReturnType<typeof useRecordingStop>;
  function Second() { second = useRecordingStop(() => {}, () => {}); return null; }
  await act(async () => { renderer = create(<><Harness /><Second /></>); });
  let firstResult!: Promise<void>;
  let secondResult!: Promise<void>;
  await act(async () => {
    firstResult = hook.handleRecordingStop(true, operation);
    secondResult = second.handleRecordingStop(true);
    await Promise.resolve();
  });
  expect(save).toHaveBeenCalledTimes(1);
  await act(async () => { finishCommit!(); await Promise.all([firstResult, secondResult]); });
  expect(acknowledge).toHaveBeenCalledTimes(1);
  expect(success).toHaveBeenCalledTimes(1);
});
test('supplied stale operation cannot set ERROR or save against a newer active session', async () => {
  nativeActive = true;
  snapshotOverride = { version: 1, runtime_id: operation.runtime_id, session: { session_id: 'newer-session', generation: '4' }, pending_ack: null };
  await mount();
  await act(async () => { await hook.handleRecordingStop(true, operation); });
  expect(save).not.toHaveBeenCalled();
  expect(acknowledge).not.toHaveBeenCalled();
  expect(setStatus).not.toHaveBeenCalled();
});
test('already completed supplied operation is a silent no-op', async () => {
  snapshotOverride = { version: 1, runtime_id: operation.runtime_id, session: null, pending_ack: null,
    last_outcome: { outcome: 'saved', session: operation.payload.session } };
  await mount();
  await act(async () => { await hook.handleRecordingStop(true, operation); });
  expect(save).not.toHaveBeenCalled();
  expect(acknowledge).not.toHaveBeenCalled();
  expect(setStatus).not.toHaveBeenCalled();
});

test('discard terminal reservation makes queued UI Stop a no-op before any legacy save', async () => {
  snapshotOverride = { version: 1, runtime_id: operation.runtime_id, phase: 'discarding', session: operation.payload.session,
    terminal_intent: { kind: 'discard', operation_id: 'cleanup-operation' }, pending_ack: null };
  let instance!: ReturnType<typeof useRecordingStop>;
  function DiscardHarness() { instance = useRecordingStop(() => {}, () => {}); return null; }
  await act(async () => { renderer = create(<DiscardHarness />); });
  await act(async () => { await instance.handleRecordingStop(true); });
  expect(save).not.toHaveBeenCalled(); expect(acknowledge).not.toHaveBeenCalled(); expect(clear).not.toHaveBeenCalled();
});
