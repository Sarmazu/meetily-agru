import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { TranscriptUpdate } from '../../src/types';
const originalCore = { ...await import('@tauri-apps/api/core') };
const originalEvents = { ...await import('@tauri-apps/api/event') };
const originalState = { ...await import('@/contexts/RecordingStateContext') };
const originalRecording = { ...await import('@/services/recordingService') };
const originalTranscripts = { ...await import('@/services/transcriptService') };
const originalIndexed = { ...await import('@/services/indexedDBService') };
const originalStorage = { ...await import('@/services/storageService') };
const originalSummary = { ...await import('@/lib/summary-language-preferences') };
const originalTooltip = { ...await import('@/components/ui/tooltip') };
const originalMotion = { ...await import('framer-motion') };
const originalSonner = { ...await import('sonner') };
let started: (() => Promise<void>) | undefined;
let update: ((value: TranscriptUpdate) => void) | undefined;
let metadata: any;
const stored: any[] = [];
const save = mock(async (_title: string, _transcripts: any[]) => ({ meeting_id: 'recovered-synthetic' }));
const Host = ({ children }: { children?: React.ReactNode }) => <div>{children}</div>;
const noop = () => {};
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke: async (command: string) => command === 'get_meeting_folder_path' ? 'synthetic-folder' : { status: 'success' } }));
mock.module('@tauri-apps/api/event', () => ({ ...originalEvents, listen: async () => noop }));
mock.module('@/contexts/RecordingStateContext', () => ({ ...originalState, useRecordingState: () => ({ isRecording: false }) }));
mock.module('@/services/recordingService', () => ({ ...originalRecording, recordingService: {
  onRecordingStarted: async (callback: any) => { started = callback; return noop; }, onRecordingStopped: async () => noop,
  getRecordingMeetingName: async () => 'synthetic',
  snapshot: async () => ({ version: 0, session: null }),
  discardedSessions: async () => [],
} }));
mock.module('@/services/transcriptService', () => ({ ...originalTranscripts, transcriptService: {
  onTranscriptUpdate: async (callback: any) => { update = callback; return noop; }, getTranscriptHistory: async () => [],
} }));
mock.module('@/services/indexedDBService', () => ({ ...originalIndexed, indexedDBService: {
  init: async () => {}, saveMeetingMetadata: async (value: any) => { metadata = value; }, getMeetingMetadata: async () => metadata,
  saveTranscript: async (meetingId: string, value: any) => { stored.push({ ...value, meetingId, sequenceId: value.sequence_id, storedAt: Date.now() }); },
  getTranscripts: async () => stored, markMeetingSaved: async () => {},
} }));
mock.module('@/services/storageService', () => ({ ...originalStorage, storageService: { saveMeeting: save } }));
mock.module('@/lib/summary-language-preferences', () => ({ ...originalSummary, applyPinnedSummaryLanguageToMeeting: async () => true }));
mock.module('@/components/ui/tooltip', () => ({ Tooltip: Host, TooltipContent: Host, TooltipTrigger: Host }));
mock.module('framer-motion', () => ({ motion: { div: Host }, AnimatePresence: Host }));
mock.module('sonner', () => ({ toast: { success: noop, error: noop, warning: noop } }));
const originals = { window: globalThis.window, localStorage: globalThis.localStorage, sessionStorage: globalThis.sessionStorage };
const memory = new Map<string, string>();
const storage = { getItem: (key: string) => memory.get(key) ?? null, setItem: (key: string, value: string) => memory.set(key, value), removeItem: (key: string) => memory.delete(key) };
Object.assign(globalThis, { window: { addEventListener: noop, removeEventListener: noop, localStorage: storage }, localStorage: storage, sessionStorage: storage });
const { TranscriptProvider, useTranscripts } = await import('../../src/contexts/TranscriptContext');
const { useTranscriptRecovery } = await import('../../src/hooks/useTranscriptRecovery');
const { TranscriptView } = await import('../../src/components/TranscriptView');
const { ConfidenceIndicator } = await import('../../src/components/ConfidenceIndicator');
let context: ReturnType<typeof useTranscripts>;
let recovery: ReturnType<typeof useTranscriptRecovery>;
let renderer: ReactTestRenderer | undefined;
function Harness() { context = useTranscripts(); recovery = useTranscriptRecovery(); return <TranscriptView transcripts={context.transcripts} enableStreaming={false} />; }
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; stored.length = 0; memory.clear(); save.mockClear();
});
afterAll(() => {
  Object.assign(globalThis, originals);
  mock.module('@tauri-apps/api/core', () => originalCore); mock.module('@tauri-apps/api/event', () => originalEvents);
  mock.module('@/contexts/RecordingStateContext', () => originalState); mock.module('@/services/recordingService', () => originalRecording);
  mock.module('@/services/transcriptService', () => originalTranscripts); mock.module('@/services/indexedDBService', () => originalIndexed);
  mock.module('@/services/storageService', () => originalStorage); mock.module('@/lib/summary-language-preferences', () => originalSummary);
  mock.module('@/components/ui/tooltip', () => originalTooltip); mock.module('framer-motion', () => originalMotion); mock.module('sonner', () => originalSonner);
});
test('missing confidence survives event/context/recovery while legacy zero retains its indicator', async () => {
  await act(async () => { renderer = create(<TranscriptProvider><Harness /></TranscriptProvider>); });
  await act(async () => { await started!(); });
  const base = { timestamp: 'synthetic-time', source: 'Audio', chunk_start_time: 0, is_partial: false, audio_start_time: 0, audio_end_time: 1, duration: 1 };
  await act(async () => {
    update!({ ...base, sequence_id: 1, text: 'synthetic GigaAM phrase' });
    update!({ ...base, sequence_id: 2, text: 'synthetic legacy phrase', confidence: 0 });
    context.flushBuffer();
  });
  expect(context.transcripts.length).toBe(2);
  expect(context.transcripts[0].confidence).toBeUndefined();
  expect(context.transcripts[1].confidence).toBe(0);
  expect(stored[0].confidence).toBeUndefined();
  expect(stored[1].confidence).toBe(0);
  expect(renderer!.root.findAllByType(ConfidenceIndicator).length).toBe(1);
  expect(renderer!.root.findAllByType(ConfidenceIndicator)[0].props.confidence).toBe(0);
  await act(async () => { expect((await recovery.recoverMeeting(metadata.meetingId)).success).toBe(true); });
  const recovered = (save.mock.calls[0] as unknown as [string, any[]])[1];
  expect(recovered[0].confidence).toBeUndefined();
  expect(JSON.stringify(recovered[0])).not.toContain('confidence');
  expect(recovered[1].confidence).toBe(0);
});
