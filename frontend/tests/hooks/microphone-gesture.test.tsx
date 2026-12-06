import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
const core = { ...await import('@tauri-apps/api/core') };
const events = { ...await import('@tauri-apps/api/event') };
let status = { enabled: false, supported: true, observing: false, endpoint_generation: '0', error: null as string | null };
let fail = false;
let setResponse: typeof status | undefined;
let getFails = false;
let listenFails = false;
let pending: Promise<void> | undefined;
let release!: () => void;
let listener: ((event: { payload: typeof status }) => void) | undefined;
const invoke = mock(async (command: string, args?: { enabled: boolean }) => {
  if (command === 'get_microphone_gesture' && getFails) throw new Error('Synthetic read failure');
  if (command === 'set_microphone_gesture') {
    if (pending) await pending;
    if (fail) throw new Error('Synthetic save failure');
    if (setResponse) return setResponse;
    status = { ...status, enabled: args!.enabled, observing: args!.enabled };
  }
  return { ...status };
});
mock.module('@tauri-apps/api/core', () => ({ ...core, invoke }));
mock.module('@tauri-apps/api/event', () => ({ ...events, listen: async (_: string, callback: typeof listener) => { if (listenFails) throw new Error('Synthetic listener failure'); listener = callback; return () => { listener = undefined; }; } }));
const { MicrophoneGesture } = await import('@/components/MicrophoneGesture');
let renderer: ReactTestRenderer;
afterEach(async () => { if (renderer) await act(async () => renderer.unmount()); status = { enabled: false, supported: true, observing: false, endpoint_generation: '0', error: null }; fail = false; setResponse = undefined; getFails = false; listenFails = false; pending = undefined; invoke.mockClear(); });
afterAll(() => { mock.module('@tauri-apps/api/core', () => core); mock.module('@tauri-apps/api/event', () => events); });
const toggle = () => renderer.root.findByProps({ id: 'microphone-gesture-enabled' });
async function mount() { await act(async () => { renderer = create(<MicrophoneGesture />); }); }
test('default off; UI waits for native commit and shows failed save without losing enabled opt-in', async () => {
  await mount(); expect(toggle().props.checked).toBe(false);
  pending = new Promise<void>(resolve => { release = resolve; });
  let applying!: Promise<void>;
  await act(async () => { applying = toggle().props.onCheckedChange(true); });
  expect(toggle().props.checked).toBe(false); expect(toggle().props.disabled).toBe(true);
  await act(async () => { release(); await applying; });
  expect(toggle().props.checked).toBe(true);
  fail = true;
  await act(async () => { await toggle().props.onCheckedChange(false); });
  expect(toggle().props.checked).toBe(true);
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('Synthetic save failure');
  await act(async () => { listener?.({ payload: { ...status, error: null } }); });
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('Synthetic save failure');
  expect(invoke.mock.calls.map(call => call[0])).toEqual(['get_microphone_gesture', 'set_microphone_gesture', 'set_microphone_gesture']);
});
test('native observation errors remain visible; unsupported OS cannot toggle; listener cleans up', async () => {
  status = { ...status, enabled: true, supported: false, error: 'Windows only' };
  await mount(); expect(toggle().props.disabled).toBe(true); expect(toggle().props.checked).toBe(true);
  await act(async () => { listener?.({ payload: { ...status, supported: true, error: 'Microphone identity unavailable or ambiguous' } }); });
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('ambiguous');
  expect(renderer.root.findByProps({ role: 'status' }).children.join('')).toContain('observation is unavailable');
  await act(async () => renderer.unmount()); expect(listener).toBeUndefined();
});

test('read or listener failure can be retried without remounting settings', async () => {
  getFails = true;
  await mount();
  expect(toggle().props.disabled).toBe(true);
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('read failure');
  getFails = false;
  await act(async () => { renderer.root.findAllByType('button').find(node => node.children.includes('Reload microphone gesture'))!.props.onClick(); });
  expect(toggle().props.disabled).toBe(false);
  await act(async () => renderer.unmount());
  listenFails = true;
  await mount();
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('listener failure');
  listenFails = false;
  await act(async () => { renderer.root.findAllByType('button').find(node => node.children.includes('Reload microphone gesture'))!.props.onClick(); });
  expect(toggle().props.disabled).toBe(false);
  expect(listener).toBeDefined();
});

test('a newer native status event wins over a delayed Set response', async () => {
  await mount();
  pending = new Promise<void>(resolve => { release = resolve; });
  setResponse = { ...status, enabled: true, observing: true, endpoint_generation: '1' };
  await act(async () => { toggle().props.onCheckedChange(true); });
  await act(async () => { listener?.({ payload: { ...status, enabled: true, observing: false, endpoint_generation: '2', error: 'New endpoint unavailable' } }); });
  await act(async () => { release(); await pending; });
  expect(toggle().props.checked).toBe(true);
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('New endpoint unavailable');
  expect(renderer.root.findByProps({ role: 'status' }).children.join('')).toContain('observation is unavailable');
});
