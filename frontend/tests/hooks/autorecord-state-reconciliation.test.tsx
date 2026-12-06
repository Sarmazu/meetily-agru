import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { AutorecordSnapshot } from '@/services/recordingService';
const originalEvents = { ...await import('@tauri-apps/api/event') };
const originalRecording = { ...await import('@/services/recordingService') };
const previousWindow = globalThis.window;
Object.assign(globalThis, { window: { __TAURI__: true } });
const listeners = new Map<string, Set<(event: { payload: any }) => unknown>>();
let native: AutorecordSnapshot;
let deferredSnapshot: Promise<AutorecordSnapshot> | undefined;
const snapshot = mock(async () => deferredSnapshot ?? native);
const service = Object.assign(Object.create(originalRecording.recordingService), {
  snapshot,
  isRecording: async () => native.phase === 'recording',
  getRecordingState: async () => ({ is_recording: native.phase === 'recording', is_paused: false,
    is_active: native.phase === 'recording', recording_duration: null, active_duration: null, session_metadata: native }),
});
mock.module('@/services/recordingService', () => ({ ...originalRecording, recordingService: service }));
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents, listen: async (name: string, callback: any) => {
  if (!listeners.has(name)) listeners.set(name, new Set());
  listeners.get(name)!.add(callback);
  return () => { listeners.get(name)?.delete(callback); };
} }));
const { RecordingStateProvider, useRecordingState, RecordingStatus } = await import('@/contexts/RecordingStateContext');
const { useRecordingStateSync } = await import('@/hooks/useRecordingStateSync');
let context!: ReturnType<typeof useRecordingState>;
function StateHarness() { context = useRecordingState(); return null; }
let sync!: ReturnType<typeof useRecordingStateSync>;
const setRecording = mock((_value: boolean) => {});
const setMeeting = mock((_value: boolean) => {});
function SyncHarness({ recording }: { recording: boolean }) { sync = useRecordingStateSync(recording, setRecording, setMeeting); return null; }
let renderer: ReactTestRenderer | undefined;
const flush = () => new Promise(resolve => setTimeout(resolve, 0));
const ref = (id: string, generation: string) => ({ session_id: id, generation });
const snap = (session: ReturnType<typeof ref> | null, sequence: string, phase: string): AutorecordSnapshot => ({
  version: 1, runtime_id: 'runtime', sequence, phase, session, pending_ack: null,
});
async function emit(name: string, payload: any) { for (const fn of listeners.get(name) ?? []) fn({ payload }); await flush(); }
afterEach(async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; listeners.clear(); deferredSnapshot = undefined; snapshot.mockClear(); setRecording.mockClear(); setMeeting.mockClear(); });
afterAll(() => { mock.module('@tauri-apps/api/event', () => originalEvents); mock.module('@/services/recordingService', () => originalRecording); Object.assign(globalThis, { window: previousWindow }); });
test('actual state provider ignores late cleanup and started events from A after B starts', async () => {
  const a = ref('A', '1'); const b = ref('B', '2');
  native = snap(a, '5', 'recording');
  await act(async () => { renderer = create(<RecordingStateProvider><StateHarness /></RecordingStateProvider>); await flush(); });
  await act(async () => { await emit('recording-started', { session: a }); });
  native = snap(b, '20', 'recording');
  await act(async () => { await emit('recording-started', { session: b }); });
  await act(async () => { await emit('autorecord_event_v1', snap(a, '10', 'cleanup_pending')); });
  expect(context.isRecording).toBe(true); expect(context.status).toBe(RecordingStatus.RECORDING);
  await act(async () => { await emit('recording-started', { session: a }); });
  await act(async () => { await emit('autorecord_event_v1', { ...snap(null, '11', 'idle'), last_outcome: { outcome: 'discarded', session: a } }); });
  expect(context.isRecording).toBe(true); expect(context.status).toBe(RecordingStatus.RECORDING);
});
test('started reconciliation tolerates a transient persistence read through native recording metadata', async () => {
  const a = ref('A', '1'); native = snap(a, '5', 'recording');
  await act(async () => { renderer = create(<RecordingStateProvider><StateHarness /></RecordingStateProvider>); await flush(); });
  snapshot.mockRejectedValueOnce(new Error('synthetic persistence read failure'));
  await act(async () => { await emit('recording-started', { session: a }); });
  expect(context.isRecording).toBe(true); expect(context.status).toBe(RecordingStatus.RECORDING);
});
test('polls do not overlap and an old disposed response cannot overwrite the new phase', async () => {
  const oldInterval = globalThis.setInterval; const oldClear = globalThis.clearInterval;
  const ticks: (() => void)[] = [];
  Object.assign(globalThis, { setInterval: (fn: () => void) => { ticks.push(fn); return 1; }, clearInterval: () => {} });
  let finish!: (value: AutorecordSnapshot) => void;
  try {
    native = snap(null, '20', 'idle');
    deferredSnapshot = new Promise(resolve => { finish = resolve; });
    await act(async () => { renderer = create(<SyncHarness recording />); });
    await act(async () => { ticks[0](); ticks[0](); });
    expect(snapshot).toHaveBeenCalledTimes(1);
    deferredSnapshot = undefined;
    await act(async () => { renderer!.update(<SyncHarness recording={false} />); });
    await act(async () => { finish(snap(ref('old', '1'), '10', 'cleanup_pending')); await flush(); });
    expect(sync.isRecordingDisabled).toBe(false); expect(setRecording).not.toHaveBeenCalled();
  } finally {
    if (renderer) await act(async () => renderer!.unmount()); renderer = undefined;
    Object.assign(globalThis, { setInterval: oldInterval, clearInterval: oldClear });
  }
});
test('end proposal survives dismissal and clears on authoritative reset or replacement', async () => {
  const a = ref('end-A', '1');
  const prompt = { continue_nonce: 'keep', stop_nonce: 'save', tag: 'proposal' };
  native = { ...snap(a, '100', 'recording'), end_prompt: prompt };
  await act(async () => { renderer = create(<RecordingStateProvider><StateHarness /></RecordingStateProvider>); await flush(); });
  expect(context.endPrompt).toEqual(prompt);
  await act(async () => { await emit('autorecord_event_v1', native); });
  expect(context.endPrompt).toEqual(prompt);
  native = { ...snap(a, '101', 'recording'), end_prompt: null };
  await act(async () => { await emit('autorecord_event_v1', native); });
  expect(context.endPrompt).toBeNull();
  native = { ...snap(a, '102', 'recording'), end_prompt: prompt };
  await act(async () => { await emit('autorecord_event_v1', native); });
  expect(context.endPrompt).toEqual(prompt);
  native = snap(ref('end-B', '2'), '103', 'recording');
  await act(async () => { await emit('autorecord_event_v1', native); });
  expect(context.endPrompt).toBeUndefined();
});
