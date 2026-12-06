import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { AutorecordSnapshot, SaveOperation } from '@/services/recordingService';
const originalRouter = { ...await import('next/navigation') };
mock.module('next/navigation', () => ({ ...originalRouter, useRouter: () => ({ push() {} }) }));
const originalNavigation = { ...await import('@/services/notificationNavigation') };
mock.module('@/services/notificationNavigation', () => ({ connectNotificationNavigation: async () => () => {} }));
const originalEvents = { ...await import('@tauri-apps/api/event') };
const originalRecording = { ...await import('@/services/recordingService') };
const originalStop = { ...await import('@/hooks/useRecordingStop') };
const callbacks = new Map<string, (event: { payload: any }) => void>();
const save = mock(async (_callApi: boolean, _operation?: SaveOperation) => {});
let rejectSnapshot: ((error: Error) => void) | undefined;
let resolveSnapshot: ((snapshot: AutorecordSnapshot) => void) | undefined;
let snapshotPromise: Promise<AutorecordSnapshot>;
const listen = mock(async (name: string, callback: (event: { payload: any }) => void) => {
  callbacks.set(name, callback);
  return () => { callbacks.delete(name); };
});
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents, listen }));
mock.module('@/services/recordingService', () => ({ ...originalRecording, recordingService: { snapshot: () => snapshotPromise } }));
mock.module('@/hooks/useRecordingStop', () => ({ ...originalStop, useRecordingStop: () => ({ handleRecordingStop: save }) }));
const { RecordingPostProcessingProvider } = await import('../../src/contexts/RecordingPostProcessingProvider');
const pending: AutorecordSnapshot & { pending_ack: Extract<NonNullable<AutorecordSnapshot['pending_ack']>, { kind: 'save' }> } = {
  version: 1, runtime_id: 'runtime-one', sequence: '10', phase: 'finalizing_save',
  session: { session_id: 'session-one', generation: '1' },
  pending_ack: { kind: 'save', required_layers: ['meeting_db'], acknowledged_layers: [], payload: {
    session: { session_id: 'session-one', generation: '1' }, operation_id: 'operation-one',
    native_saved: true, artifact_ref: 'session-one', transcript_ref: 'session-one',
    meeting_title: 'Synthetic meeting', folder_path: 'synthetic-folder',
    transcripts: [{ id: 'segment-one', text: 'Synthetic transcript', timestamp: '00:01' }],
  } },
};
let renderer: ReactTestRenderer | undefined;
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined; save.mockClear(); callbacks.clear();
});
afterAll(() => {
  mock.module('next/navigation', () => originalRouter);
  mock.module('@/services/notificationNavigation', () => originalNavigation);
  mock.module('@tauri-apps/api/event', () => originalEvents);
  mock.module('@/services/recordingService', () => originalRecording);
  mock.module('@/hooks/useRecordingStop', () => originalStop);
});
async function mount() {
  snapshotPromise = new Promise((resolve, reject) => { resolveSnapshot = resolve; rejectSnapshot = reject; });
  await act(async () => { renderer = create(<RecordingPostProcessingProvider>test</RecordingPostProcessingProvider>); });
}
test('subscribe before snapshot; full missed save operation replays on every remount', async () => {
  for (let attempt = 0; attempt < 2; attempt++) {
    await mount();
    expect(callbacks.has('autorecord_event_v1')).toBe(true);
    await act(async () => { resolveSnapshot!(pending); });
    expect(save).toHaveBeenCalledTimes(attempt + 1);
    expect(save.mock.calls[attempt]).toEqual([true, { runtime_id: pending.runtime_id, payload: pending.pending_ack!.payload }]);
    await act(async () => renderer!.unmount());
    renderer = undefined;
    expect(callbacks.size).toBe(0);
  }
});
test('buffered duplicate/stale events do not replay the snapshot save twice', async () => {
  await mount();
  callbacks.get('autorecord_event_v1')!({ payload: pending });
  await act(async () => { resolveSnapshot!(pending); });
  await act(async () => callbacks.get('autorecord_event_v1')!({ payload: { ...pending, sequence: '9' } }));
  expect(save).toHaveBeenCalledTimes(1);
});
test('failure update retains operation without an uncontrolled retry loop', async () => {
  await mount();
  await act(async () => { resolveSnapshot!(pending); });
  await act(async () => callbacks.get('autorecord_event_v1')!({ payload: { ...pending, sequence: '11', phase: 'retryable_save_failure' } }));
  expect(save).toHaveBeenCalledTimes(1);
});

test('initial snapshot rejection recovers on a later native event', async () => {
  await mount();
  await act(async () => { rejectSnapshot!(new Error('synthetic initial snapshot unavailable')); });
  snapshotPromise = Promise.resolve(pending);
  await act(async () => { callbacks.get('autorecord_event_v1')!({ payload: pending }); });
  expect(save).toHaveBeenCalledTimes(1);
  expect(save.mock.calls[0]).toEqual([true, { runtime_id: pending.runtime_id, payload: pending.pending_ack!.payload }]);
});
