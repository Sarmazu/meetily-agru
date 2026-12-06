import { afterAll, beforeEach, expect, mock, test } from 'bun:test';
const originalCore = { ...await import('@tauri-apps/api/core') };
const originalEvents = { ...await import('@tauri-apps/api/event') };
let pending: { request_id: string; meeting_id: string } | null;
let failure: string | null;
let rejectAck = false;
let pendingOverride: (() => Promise<{ request_id: string; meeting_id: string } | null>) | undefined;
let permanentFailure: string | undefined;
const listeners = new Map<string, () => void>();
const invoke = mock(async (name: string, args?: { requestId: string }) => {
  if (name === 'pending_notification_navigation') {
    if (pendingOverride) return pendingOverride();
    if (permanentFailure) throw permanentFailure;
    if (failure) { const error = failure; failure = null; throw error; }
    return pending;
  }
  if (name === 'acknowledge_notification_navigation') {
    if (rejectAck) throw new Error('Synthetic disconnect');
    if (pending?.request_id === args?.requestId) pending = null;
    return true;
  }
  throw new Error('Unexpected command');
});
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke }));
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents,
  listen: async (name: string, callback: () => void) => { listeners.set(name, callback); return () => { listeners.delete(name); }; },
}));
const { connectNotificationNavigation } = await import('../../src/services/notificationNavigation');
const flush = () => new Promise(resolve => setTimeout(resolve, 0));
beforeEach(() => { pendingOverride = undefined; permanentFailure = undefined; pending = null; failure = null; rejectAck = false; listeners.clear(); invoke.mockClear(); });
afterAll(() => { mock.module('@tauri-apps/api/core', () => originalCore); mock.module('@tauri-apps/api/event', () => originalEvents); });
test('queued before listener is delivered through the existing route and acknowledged', async () => {
  pending = { request_id: 'request-one', meeting_id: 'meeting_one-2' };
  const navigate = mock(() => {}); const error = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, error); await flush();
  expect(navigate).toHaveBeenCalledWith('/meeting-details?id=meeting_one-2'); expect(pending).toBeNull(); expect(error).not.toHaveBeenCalled(); stop();
});
test('failed ack retains native request for remount and subsequent delivery', async () => {
  pending = { request_id: 'request-one', meeting_id: 'meeting-one' }; rejectAck = true;
  const first = mock(() => {}); const stop = await connectNotificationNavigation(first, () => {}); await flush(); stop();
  expect(pending).not.toBeNull(); rejectAck = false;
  const second = mock(() => {}); const stopAgain = await connectNotificationNavigation(second, () => {}); await flush(); stopAgain();
  expect(second).toHaveBeenCalledTimes(1); expect(pending).toBeNull();
});
test('missing repository meeting produces an understandable error without navigation', async () => {
  failure = 'This saved meeting is no longer available.';
  const navigate = mock(() => {}); const error = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, error); await flush(); stop();
  expect(navigate).not.toHaveBeenCalled(); expect(error).toHaveBeenCalledWith('This saved meeting is no longer available.');
});
test('event payload is never trusted as navigation; invalid native payload stays unacknowledged', async () => {
  const navigate = mock(() => {}); const error = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, error); await flush();
  pending = { request_id: 'request-one', meeting_id: '../bad?command=x' };
  listeners.get('notification-navigation-ready')!(); await flush(); stop();
  expect(navigate).not.toHaveBeenCalled(); expect(error).toHaveBeenCalledTimes(1); expect(pending).not.toBeNull();
});

test('a wakeup received while a pending call returns null is preserved', async () => {
  let finish!: (value: null) => void;
  pendingOverride = () => new Promise(resolve => { finish = resolve; });
  const navigate = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, () => {});
  pending = { request_id: 'late-request', meeting_id: 'late-meeting' };
  listeners.get('notification-navigation-ready')!();
  pendingOverride = undefined; finish(null); await flush(); stop();
  expect(navigate).toHaveBeenCalledTimes(1); expect(pending).toBeNull();
});
test('a wakeup received while a pending call rejects is preserved', async () => {
  let fail!: (reason: Error) => void;
  pendingOverride = () => new Promise((_resolve, reject) => { fail = reject; });
  const navigate = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, () => {});
  pending = { request_id: 'late-request', meeting_id: 'late-meeting' };
  listeners.get('notification-navigation-ready')!();
  pendingOverride = undefined; fail(new Error('synthetic consumed error')); await flush(); stop();
  expect(navigate).toHaveBeenCalledTimes(1); expect(pending).toBeNull();
});
test('a consumed native error cannot strand a subsequent queued meeting without another event', async () => {
  failure = 'This saved meeting is no longer available.';
  pending = { request_id: 'ready-request', meeting_id: 'ready-meeting' };
  const navigate = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, () => {});
  await new Promise(resolve => setTimeout(resolve, 140)); stop();
  expect(navigate).toHaveBeenCalledTimes(1); expect(pending).toBeNull();
});
test('transient acknowledgement failure retries without navigating twice', async () => {
  pending = { request_id: 'request-one', meeting_id: 'meeting-one' }; rejectAck = true;
  const navigate = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, () => {}); await flush();
  rejectAck = false;
  await new Promise(resolve => setTimeout(resolve, 140)); stop();
  expect(navigate).toHaveBeenCalledTimes(1); expect(pending).toBeNull();
});
test('permanent native failure is bounded to three delayed retries', async () => {
  permanentFailure = 'synthetic persistent unavailable';
  const navigate = mock(() => {});
  const stop = await connectNotificationNavigation(navigate, () => {});
  await new Promise(resolve => setTimeout(resolve, 1800)); stop();
  expect(navigate).not.toHaveBeenCalled();
  expect(invoke.mock.calls.filter(call => call[0] === 'pending_notification_navigation')).toHaveLength(4);
});
test('ack waits for route confirmation and interrupted navigation remains pending', async () => {
  pending = { request_id: 'request-one', meeting_id: 'meeting-one' };
  let confirm!: () => void;
  const stop = await connectNotificationNavigation(() => new Promise<void>(resolve => { confirm = resolve; }), () => {});
  await flush();
  expect(invoke.mock.calls.some(call => call[0] === 'acknowledge_notification_navigation')).toBe(false);
  stop(); confirm(); await flush();
  expect(pending).not.toBeNull();
});
