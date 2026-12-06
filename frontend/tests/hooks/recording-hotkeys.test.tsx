import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
const core = { ...await import('@tauri-apps/api/core') };
const events = { ...await import('@tauri-apps/api/event') };
let supported = true;
let registered = true;
let nativeError: string | null = null;
let getFails = false;
let statusChanged: ((event: { payload: unknown }) => void) | undefined;
let committed = { start: null as string | null, stop: null as string | null };
let fail = false;
let finish!: () => void;
let pending: Promise<void> | undefined;
const invoke = mock(async (command: string, args?: { bindings: typeof committed }) => {
  if (command === 'get_recording_hotkeys' && getFails) throw new Error('Synthetic startup read failure');
  if (command === 'set_recording_hotkeys') {
    if (pending) await pending;
    if (fail) throw new Error('Synthetic OS conflict');
    committed = args!.bindings;
  }
  return { bindings: committed, supported, registered, error: nativeError };
});
mock.module('@tauri-apps/api/core', () => ({ ...core, invoke }));
mock.module('@tauri-apps/api/event', () => ({ ...events, listen: async (_: string, callback: typeof statusChanged) => { statusChanged = callback; return () => { statusChanged = undefined; }; } }));
const { RecordingHotkeys } = await import('@/components/RecordingHotkeys');
let renderer: ReactTestRenderer;
afterEach(async () => { if (renderer) await act(async () => renderer.unmount()); committed = { start: null, stop: null }; fail = false; supported = true; registered = true; nativeError = null; getFails = false; pending = undefined; invoke.mockClear(); });
afterAll(() => { mock.module('@tauri-apps/api/core', () => core); mock.module('@tauri-apps/api/event', () => events); });
async function mount() { await act(async () => { renderer = create(<RecordingHotkeys />); }); }
const button = (text: string) => renderer.root.findAllByType('button').find(node => node.children.includes(text))!;
const status = () => renderer.root.findByProps({ role: 'status' }).children.join('');
test('fresh defaults empty; Apply waits for native commit; reload and Clear preserve transaction results', async () => {
  await mount();
  expect(renderer.root.findAllByType('input').map(node => node.props.value)).toEqual(['', '']);
  await act(async () => { renderer.root.findAllByType('input')[0].props.onChange({ target: { value: 'Ctrl+Alt+R' } }); });
  pending = new Promise(resolve => { finish = resolve; });
  await act(async () => { button('Apply shortcuts').props.onClick(); });
  expect(status()).not.toContain('saved'); expect(committed.start).toBeNull();
  await act(async () => { finish(); });
  expect(status()).toBe('Shortcuts saved'); expect(committed.start).toBe('Ctrl+Alt+R');
  await act(async () => renderer.unmount()); await mount();
  expect(renderer.root.findAllByType('input')[0].props.value).toBe('Ctrl+Alt+R');
  await act(async () => { button('Clear shortcuts').props.onClick(); });
  expect(committed).toEqual({ start: null, stop: null });
});
test('native conflict is accessible and leaves active assignments unchanged without success message', async () => {
  committed = { start: 'Ctrl+Alt+R', stop: 'Ctrl+Alt+S' }; await mount();
  fail = true;
  await act(async () => { renderer.root.findAllByType('input')[0].props.onChange({ target: { value: 'Ctrl+Alt+X' } }); });
  await act(async () => { button('Apply shortcuts').props.onClick(); });
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('Synthetic OS conflict');
  expect(status()).toContain('Start Ctrl+Alt+R'); expect(status()).not.toContain('saved');
  expect(committed.start).toBe('Ctrl+Alt+R');
});

test('startup read failure can be retried without remounting', async () => {
  getFails = true; await mount();
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('startup read failure');
  expect(button('Apply shortcuts').props.disabled).toBe(true);
  getFails = false;
  await act(async () => { button('Reload shortcuts').props.onClick(); });
  expect(button('Apply shortcuts').props.disabled).toBe(false);
  expect(status()).toContain('unassigned');
});
test('unsupported platform and startup conflict report accurate registration state', async () => {
  supported = false; registered = false; await mount();
  expect(button('Apply shortcuts').props.disabled).toBe(true);
  expect(status()).toContain('Windows only');
  await act(async () => renderer.unmount());
  supported = true; committed.start = 'Ctrl+Alt+R'; nativeError = 'Shortcut occupied at startup';
  await mount();
  expect(status()).toContain('Configured (not active) assignments');
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('occupied at startup');
});
test('runtime command errors update an open settings panel without replacing a draft', async () => {
  await mount();
  await act(async () => { renderer.root.findAllByType('input')[0].props.onChange({ target: { value: 'Ctrl+Alt+X' } }); });
  await act(async () => { statusChanged!({ payload: { bindings: committed, supported: true, registered: true, error: 'Recording model unavailable' } }); });
  expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toContain('model unavailable');
  expect(renderer.root.findAllByType('input')[0].props.value).toBe('Ctrl+Alt+X');
});
