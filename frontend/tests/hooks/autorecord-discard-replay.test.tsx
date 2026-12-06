import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { AutorecordSnapshot, CleanupOperation } from '@/services/recordingService';
const router = { ...await import('next/navigation') };
const navigation = { ...await import('@/services/notificationNavigation') };
const events = { ...await import('@tauri-apps/api/event') };
const recording = { ...await import('@/services/recordingService') };
const indexed = { ...await import('@/services/indexedDBService') };
const stop = { ...await import('@/hooks/useRecordingStop') };
const sonner = { ...await import('sonner') };
const callbacks = new Map<string, (event: { payload: any }) => void>();
const order: string[] = [];
let finishCommit!: () => void;
let rejectCommit!: (error: Error) => void;
let commit: Promise<void>;
let current: AutorecordSnapshot;
const session = { session_id: 'cancelled-A', generation: '1' };
const pending: AutorecordSnapshot = {
  version: 1, runtime_id: 'runtime', sequence: '7', session, phase: 'cleanup_pending',
  terminal_intent: { kind: 'discard', operation_id: 'cleanup-A' },
  pending_ack: { kind: 'cleanup', required_layers: ['indexeddb_recovery'], acknowledged_layers: [], payload: {
    session, operation_id: 'cleanup-A', artifact_ref: session.session_id,
    indexeddb_recovery_ref: session.session_id, discard_intent_ref: session.session_id, meeting_id: null,
  } },
};
const save = mock(async () => {});
const cleanup = mock(async (key: string) => { order.push(`delete:${key}`); await commit; order.push('indexeddb-committed'); });
const ack = mock(async (_operation: CleanupOperation, failure = false) => {
  order.push(failure ? 'failure-ack' : 'cleanup-ack');
  if (!failure) current = { version: 1, runtime_id: 'runtime', sequence: '8', phase: 'idle', session: null, pending_ack: null, last_outcome: { outcome: 'discarded', session } };
});
const retryNative = mock(async () => { order.push('native-retry'); });
const errorToast = mock((_message: string, _options?: any) => {});
mock.module('next/navigation', () => ({ ...router, useRouter: () => ({ push() {} }) }));
mock.module('@/services/notificationNavigation', () => ({ ...navigation, connectNotificationNavigation: async () => () => {} }));
mock.module('@tauri-apps/api/event', () => ({ ...events, listen: async (name: string, callback: any) => { callbacks.set(name, callback); return () => { callbacks.delete(name); }; } }));
mock.module('@/services/recordingService', () => ({ ...recording, recordingService: {
  snapshot: async () => current, acknowledgeCleanup: ack, retryCleanup: retryNative,
} }));
mock.module('@/services/indexedDBService', () => ({ ...indexed, indexedDBService: { discardSession: cleanup } }));
mock.module('@/hooks/useRecordingStop', () => ({ ...stop, useRecordingStop: () => ({ handleRecordingStop: save }) }));
mock.module('sonner', () => ({ ...sonner, toast: { error: errorToast, info: mock(() => {}) } }));
const { RecordingPostProcessingProvider } = await import('@/contexts/RecordingPostProcessingProvider');
let renderer: ReactTestRenderer | undefined;
async function mount() {
  current = pending;
  commit = new Promise<void>((resolve, reject) => { finishCommit = resolve; rejectCommit = reject; });
  await act(async () => { renderer = create(<RecordingPostProcessingProvider>synthetic</RecordingPostProcessingProvider>); });
}
afterEach(async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; order.length = 0; callbacks.clear(); save.mockClear(); cleanup.mockClear(); ack.mockClear(); errorToast.mockClear(); retryNative.mockReset(); retryNative.mockImplementation(async () => { order.push('native-retry'); }); });
afterAll(() => {
  mock.module('next/navigation', () => router); mock.module('@/services/notificationNavigation', () => navigation);
  mock.module('@tauri-apps/api/event', () => events); mock.module('@/services/recordingService', () => recording);
  mock.module('@/services/indexedDBService', () => indexed); mock.module('@/hooks/useRecordingStop', () => stop); mock.module('sonner', () => sonner);
});
test('remount replays cleanup with same identity; ack waits for IndexedDB transaction commit and never calls save', async () => {
  await mount();
  expect(order).toEqual(['delete:cancelled-A']); expect(ack).not.toHaveBeenCalled();
  await act(async () => { finishCommit(); });
  expect(order).toEqual(['delete:cancelled-A', 'indexeddb-committed', 'cleanup-ack']);
  expect(ack.mock.calls[0][0].payload.operation_id).toBe('cleanup-A'); expect(save).not.toHaveBeenCalled();
});
test('failed cleanup stays pending, reports failure, and retry keeps native operation identity', async () => {
  await mount(); await act(async () => { rejectCommit(new Error('synthetic aborted transaction')); });
  expect(order).toEqual(['delete:cancelled-A', 'failure-ack']);
  expect(errorToast).toHaveBeenCalledTimes(1); expect(save).not.toHaveBeenCalled();
  commit = Promise.resolve();
  await act(async () => { errorToast.mock.calls[0][1].action.onClick(); });
  expect(order.slice(2)).toEqual(['native-retry', 'delete:cancelled-A', 'indexeddb-committed', 'cleanup-ack']);
});
test('failure event does not loop retries and an unavailable frontend never acknowledges commit', async () => {
  await mount();
  await act(async () => renderer!.unmount()); renderer = undefined;
  await act(async () => { finishCommit(); });
  expect(ack).not.toHaveBeenCalled(); expect(save).not.toHaveBeenCalled();
});

test('two Retry clicks share one operation until its cleanup commit completes', async () => {
  await mount(); await act(async () => { rejectCommit(new Error('first transaction aborted')); });
  commit = new Promise<void>(resolve => { finishCommit = resolve; });
  const retry = errorToast.mock.calls[0][1].action.onClick;
  await act(async () => { retry(); retry(); });
  expect(retryNative).toHaveBeenCalledTimes(1); expect(cleanup).toHaveBeenCalledTimes(2);
  await act(async () => { finishCommit(); });
  expect(ack.mock.calls.filter(call => !call[1])).toHaveLength(1);
});
test('retry of an unpersisted intent reports another native failure in the UI', async () => {
  current = { ...pending, pending_ack: null };
  commit = Promise.resolve();
  await act(async () => { renderer = create(<RecordingPostProcessingProvider>synthetic</RecordingPostProcessingProvider>); });
  expect(errorToast).toHaveBeenCalledTimes(1);
  retryNative.mockRejectedValueOnce(new Error('synthetic storage failure'));
  await act(async () => { errorToast.mock.calls[0][1].action.onClick(); });
  expect(errorToast).toHaveBeenCalledTimes(2);
  expect(errorToast.mock.calls[1][0]).toContain('could not finish');
  expect(ack).not.toHaveBeenCalled(); expect(save).not.toHaveBeenCalled();
});
