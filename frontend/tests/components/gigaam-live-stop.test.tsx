import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
const originalCore = { ...await import('@tauri-apps/api/core') };
const originalPath = { ...await import('@tauri-apps/api/path') };
const originalEvents = { ...await import('@tauri-apps/api/event') };
const originalState = { ...await import('@/contexts/RecordingStateContext') };
const originalAnalytics = { ...await import('@/lib/analytics') };
const originalTooltip = { ...await import('@/components/ui/tooltip') };
const callbacks = new Map<string, (event: any) => void | Promise<void>>();
const completed = mock((_callApi?: boolean) => {});
const failed = mock(() => {});
const setStatus = mock(() => {});
let endPrompt: {continue_nonce:string;stop_nonce:string;tag:string}|undefined;
let pending = true;
let stopFails = true;
let queryGate: Promise<boolean> | undefined;
const invoke = mock(async (command: string, _args?: unknown) => {
  if (command === "autorecord_end_action_v1") return;
  if (command === 'is_recording') return queryGate ? await queryGate : pending;
  if (command === 'stop_recording') {
    if (stopFails) throw 'Transcription drain timed out; recording is still pending. Retry Stop to finish saving.';
    pending = false;
    return 'stopped';
  }
  throw new Error(command);
});
const Host = ({ children }: { children?: React.ReactNode }) => <div>{children}</div>;
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke }));
mock.module('@tauri-apps/api/path', () => ({ ...originalPath, appDataDir: async () => 'synthetic-app-data' }));
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents, listen: async (name: string, callback: any) => {
  callbacks.set(name, callback); return () => callbacks.delete(name);
} }));
mock.module('@/contexts/RecordingStateContext', () => ({ ...originalState, useRecordingState: () => ({
  isPaused: false, isStartingRecording: false, setStatus, endPrompt,
}) }));
mock.module('@/lib/analytics', () => ({ default: { trackButtonClick: mock(() => {}), trackTranscriptionSuccess: mock(() => {}), trackTranscriptionError: mock(() => {}) } }));
mock.module('@/components/ui/tooltip', () => ({ Tooltip: Host, TooltipProvider: Host, TooltipContent: Host, TooltipTrigger: Host }));
const { RecordingControls } = await import('../../src/components/RecordingControls');
let renderer: ReactTestRenderer | undefined;
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined; callbacks.clear(); completed.mockClear(); failed.mockClear(); setStatus.mockClear(); invoke.mockClear(); pending = true; stopFails = true;
  queryGate = undefined; endPrompt = undefined;
});
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('@tauri-apps/api/path', () => originalPath);
  mock.module('@tauri-apps/api/event', () => originalEvents);
  mock.module('@/contexts/RecordingStateContext', () => originalState);
  mock.module('@/lib/analytics', () => originalAnalytics);
  mock.module('@/components/ui/tooltip', () => originalTooltip);
});
async function show() {
  await act(async () => { renderer = create(<RecordingControls isRecording barHeights={[]} onRecordingStop={completed}
    onRecordingStart={() => {}} onTranscriptReceived={() => {}} onTranscriptionError={failed}
    isRecordingDisabled={false} isParentProcessing={false} />); });
}
test('pending native stop preserves data flow and offers retry without false completion', async () => {
  await show();
  await act(async () => renderer!.root.findByProps({ 'aria-label': 'Stop recording' }).props.onClick());
  expect(completed).not.toHaveBeenCalled();
  expect(failed).toHaveBeenCalled();
  const retry = renderer!.root.findAllByType('button').find(node => node.children.includes('Finish saving'));
  expect(retry).toBeDefined();
  stopFails = false;
  await act(async () => retry!.props.onClick());
  expect(completed.mock.calls).toEqual([[true]]);
});
test('terminal failure does not call successful post-stop processing', async () => {
  pending = false;
  await show();
  await act(async () => renderer!.root.findByProps({ 'aria-label': 'Stop recording' }).props.onClick());
  expect(completed).not.toHaveBeenCalled();
  expect(renderer!.root.findAllByType('button').some(node => node.children.includes('Finish saving'))).toBe(false);
});
test('active GigaAM error keeps stop/save available without invoking post-stop completion', async () => {
  await show();
  await act(async () => callbacks.get('transcription-error')!({ payload: { provider: 'gigaam', phase: 'active', actionable: true, error: 'synthetic failure', userMessage: 'Recognition failed' } }));
  expect(completed).not.toHaveBeenCalled();
  expect(setStatus).toHaveBeenCalled();
  expect(renderer!.root.findAllByType('button').some(node => node.children.includes('Finish saving'))).toBe(true);
});

test.each(['gigaam', 'localWhisper', 'parakeet'])('shutdown %s error from tray is terminal when native recording ended', async (provider) => {
  pending = false;
  await show();
  await act(async () => callbacks.get('transcription-error')!({ payload: { provider, phase: 'shutdown', actionable: false, error: 'available audio saved but recognition failed' } }));
  expect(completed).not.toHaveBeenCalled();
  expect(renderer!.root.findAllByType('button').some(node => node.children.includes('Finish saving'))).toBe(false);
});

test('a new recording clears the previous terminal stop error', async () => {
  pending = false;
  await show();
  await act(async () => callbacks.get('transcription-error')!({ payload: { provider: 'gigaam', phase: 'shutdown', error: 'synthetic terminal error' } }));
  expect(renderer!.root.findAllByProps({ role: 'alert' }).length).toBeGreaterThan(0);
  await act(async () => callbacks.get('recording-started')!({ payload: {} }));
  expect(renderer!.root.findAllByProps({ role: 'alert' }).length).toBe(0);
});

for (const next of ['start', 'stop'] as const) {
  test(`a delayed error query cannot overwrite a subsequent successful ${next}`, async () => {
    await show();
    let release!: (value: boolean) => void;
    queryGate = new Promise(resolve => { release = resolve; });
    const errorTask = callbacks.get('transcription-error')!({ payload: { provider: 'gigaam', phase: 'active', error: 'synthetic delayed error' } });
    if (next === 'start') {
      await act(async () => callbacks.get('recording-started')!({ payload: {} }));
    } else {
      stopFails = false;
      await act(async () => renderer!.root.findByProps({ 'aria-label': 'Stop recording' }).props.onClick());
      expect(completed.mock.calls).toEqual([[true]]);
    }
    await act(async () => { release(true); await errorTask; });
    expect(setStatus).not.toHaveBeenCalled();
    expect(renderer!.root.findAllByProps({ role: 'alert' }).length).toBe(0);
  });
}

test('end prompt buttons forward their own native nonce', async () => {
  endPrompt = {continue_nonce:'continue-current',stop_nonce:'stop-current',tag:'end-current'};
  await show();
  for (const [label,nonce] of [['Продолжить запись','continue-current'],['Завершить и сохранить','stop-current']]) {
    const button=renderer!.root.findAllByType('button').find(node=>node.children.includes(label));
    expect(button).toBeDefined();
    await act(async()=>{button!.props.onClick();});
    expect(invoke).toHaveBeenCalledWith('autorecord_end_action_v1',{nonce});
  }
  expect(completed).not.toHaveBeenCalled();
});
