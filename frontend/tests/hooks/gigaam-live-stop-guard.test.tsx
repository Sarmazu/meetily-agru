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
const originalTranscriptService = { ...await import('@/services/transcriptService') };
const setStatus = mock(() => {});
const clear = mock(() => {});
const save = mock(async () => ({ meeting_id: 'synthetic-meeting' }));
const flush = mock(() => {});
let active = true;
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke: async () => active }));
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents, listen: async () => () => {} }));
mock.module('@/contexts/TranscriptContext', () => ({ ...originalTranscripts, useTranscripts: () => ({
  transcriptsRef: { current: [{ text: 'preserved synthetic transcript' }] }, flushBuffer: flush, clearTranscripts: clear,
  meetingTitle: 'synthetic', markMeetingAsSaved: mock(() => {}),
}) }));
mock.module('@/components/Sidebar/SidebarProvider', () => ({ ...originalSidebar, useSidebar: () => ({ meetings: [], refetchMeetings: mock(() => {}), setCurrentMeeting: mock(() => {}), setMeetings: mock(() => {}), setIsMeetingActive: mock(() => {}) }) }));
mock.module('@/contexts/RecordingStateContext', () => ({ ...originalState, useRecordingState: () => ({ status: 'stopping', setStatus, isStopping: false, isProcessing: false, isSaving: false }) }));
mock.module('next/navigation', () => ({ ...originalNavigation, useRouter: () => ({ push: mock(() => {}) }) }));
mock.module('@/services/storageService', () => ({ ...originalStorage, storageService: { saveMeeting: save } }));
mock.module('@/services/transcriptService', () => ({ ...originalTranscriptService, transcriptService: {
  ...originalTranscriptService.transcriptService,
  getTranscriptionStatus: async () => { throw new Error('synthetic status failure'); },
} }));
const previousWindow = globalThis.window;
Object.assign(globalThis, { window: {} });
const { useRecordingStop } = await import('../../src/hooks/useRecordingStop');
let hook: ReturnType<typeof useRecordingStop>;
let renderer: ReactTestRenderer | undefined;
function Harness() { hook = useRecordingStop(() => {}, () => {}); return null; }
afterEach(async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; clear.mockClear(); save.mockClear(); flush.mockClear(); setStatus.mockClear(); active = true; });
afterAll(() => {
  Object.assign(globalThis, { window: previousWindow });
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('@tauri-apps/api/event', () => originalEvents);
  mock.module('@/contexts/TranscriptContext', () => originalTranscripts);
  mock.module('@/components/Sidebar/SidebarProvider', () => originalSidebar);
  mock.module('@/contexts/RecordingStateContext', () => originalState);
  mock.module('next/navigation', () => originalNavigation);
  mock.module('@/services/storageService', () => originalStorage);
  mock.module('@/services/transcriptService', () => originalTranscriptService);
});
for (const confirmed of [false, true]) {
  test(`${confirmed ? 'pending native recording' : 'error callback'} cannot mark completed or clear recovery`, async () => {
    await act(async () => { renderer = create(<Harness />); });
    await act(async () => { await hook.handleRecordingStop(confirmed); });
    expect(save).not.toHaveBeenCalled();
    expect(flush).not.toHaveBeenCalled();
    expect(clear).not.toHaveBeenCalled();
    expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'error')).toBe(true);
    expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'completed')).toBe(false);
  });
}
test('ended native recording with unavailable completion status preserves recovery', async () => {
  active = false;
  await act(async () => { renderer = create(<Harness />); });
  await act(async () => { await hook.handleRecordingStop(true); });
  expect(save).not.toHaveBeenCalled();
  expect(flush).not.toHaveBeenCalled();
  expect(clear).not.toHaveBeenCalled();
  expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'error')).toBe(true);
  expect(setStatus.mock.calls.some(call => (call as unknown[])[0] === 'completed')).toBe(false);
});
