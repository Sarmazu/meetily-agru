/**
 * Recording Service
 *
 * Handles all recording lifecycle Tauri backend calls and events.
 * Pure 1-to-1 wrapper - no error handling changes, exact same behavior as direct invoke/listen calls.
 */

import { invoke } from '@tauri-apps/api/core';
import { listen, UnlistenFn } from '@tauri-apps/api/event';

export type StopOutcome = 'stopped' | 'already_stopping' | 'not_active';

export interface SessionRef { session_id: string; generation: string }
export interface FinalizationPayload {
  session: SessionRef; operation_id: string; native_saved: true;
  artifact_ref: string; transcript_ref: string; meeting_title: string;
  folder_path: string | null; transcripts: import('@/types').Transcript[];
}
export interface CleanupPayload {
  session: SessionRef; operation_id: string; discard_intent_ref: string;
  artifact_ref: string; indexeddb_recovery_ref: string; meeting_id: string | null;
}
export interface CleanupOperation { runtime_id: string; payload: CleanupPayload }
export interface AutorecordSnapshot {
  end_prompt?: { continue_nonce: string; stop_nonce: string; tag: string } | null;
  version: 1; runtime_id: string; sequence: string; phase: string;
  session: SessionRef | null;
  pending_ack: ({ kind: 'save'; payload: FinalizationPayload } | { kind: 'cleanup'; payload: CleanupPayload }) & { required_layers: string[]; acknowledged_layers: string[] } | null;
  terminal_intent?: { kind: 'save' | 'discard'; operation_id: string } | null;
  last_outcome?: { outcome: string; session: SessionRef } | null;
}
export interface SaveOperation { runtime_id: string; payload: FinalizationPayload }

export interface RecordingState {
  is_recording: boolean;
  is_paused: boolean;
  is_active: boolean;
  recording_duration: number | null;
  active_duration: number | null;
  session_metadata?: AutorecordSnapshot;
}

export interface RecordingStoppedPayload {
  message: string;
  folder_path?: string;
  meeting_name?: string;
}

// Bound the start invoke: > ~40s Bluetooth mic cold-start and ~90s worst-case
// Windows device enumeration, but still finite so a hung native start settles
// the UI into ERROR instead of an eternal STARTING spinner.
const START_TIMEOUT_MS = 120000;

// ponytail: on timeout we only reject — no auto stop_recording. Calling stop
// against a stuck start could itself block; the ERROR state lets the user
// retry and the backend engine-lifecycle lock serializes that retry.
function withStartTimeout<T>(promise: Promise<T>): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error('Recording start timed out after 120s')),
      START_TIMEOUT_MS
    );
    promise.then(
      (value) => { clearTimeout(timer); resolve(value); },
      (err) => { clearTimeout(timer); reject(err); }
    );
  });
}

/**
 * Recording Service
 * Singleton service for managing recording lifecycle operations
 */
export class RecordingService {
  async snapshot(): Promise<AutorecordSnapshot> {
    return invoke<AutorecordSnapshot>('autorecord_reconcile_cleanup_v1');
  }
  async discardedSessions(): Promise<string[]> {
    return invoke<string[]>('autorecord_discarded_sessions_v1');
  }
  async retryCleanup(session: SessionRef, operationId: string): Promise<void> {
    return invoke('autorecord_retry_cleanup_v1', { expected: session, operationId });
  }
  async acknowledgeCleanup(operation: CleanupOperation, failure = false): Promise<void> {
    return invoke('autorecord_ack_v1', { ack: {
      version: 1, runtime_id: operation.runtime_id, session: operation.payload.session,
      operation_id: operation.payload.operation_id, layer: 'indexeddb_recovery',
      outcome: failure ? 'retryable_failure' : 'complete', meeting_id: null,
      error_code: failure ? 'indexeddb_cleanup_failed' : null,
    } });
  }
  async acknowledgeSave(operation: SaveOperation, meetingId: string | null, failure = false): Promise<void> {
    return invoke('autorecord_ack_v1', { ack: {
      version: 1, runtime_id: operation.runtime_id, session: operation.payload.session,
      operation_id: operation.payload.operation_id, layer: 'meeting_db',
      outcome: failure ? 'retryable_failure' : 'complete', meeting_id: meetingId,
      error_code: failure ? 'frontend_save_failed' : null,
    } });
  }

  /**
   * Check if recording is currently active
   * @returns Promise<boolean>
   */
  async isRecording(): Promise<boolean> {
    return invoke<boolean>('is_recording');
  }

  /**
   * Get comprehensive recording state (includes durations)
   * @returns Promise with full recording state
   */
  async getRecordingState(): Promise<RecordingState> {
    return invoke<RecordingState>('get_recording_state');
  }

  /**
   * Get current meeting name
   * @returns Promise<string | null>
   */
  async getRecordingMeetingName(): Promise<string | null> {
    return invoke<string | null>('get_recording_meeting_name');
  }

  /**
   * Start recording (no device configuration)
   * @returns Promise<void>
   */
  async startRecording(): Promise<void> {
    return withStartTimeout(invoke('start_recording'));
  }

  /**
   * Start recording with device configuration and meeting name
   * @param micDeviceName - Microphone device name (null for default)
   * @param systemDeviceName - System audio device name (null for default)
   * @param meetingName - Meeting name/title
   * @returns Promise<void>
   */
  async startRecordingWithDevices(
    micDeviceName: string | null,
    systemDeviceName: string | null,
    meetingName: string
  ): Promise<void> {
    return withStartTimeout(invoke('start_recording_with_devices_and_meeting', {
      micDeviceName,
      systemDeviceName,
      meetingName
    }));
  }

  /**
   * Stop recording and save to file
   * @param savePath - Path to save audio file
   * @returns The shutdown ownership outcome
   */
  async stopRecording(savePath: string): Promise<StopOutcome> {
    return invoke('stop_recording', {
      args: { save_path: savePath }
    });
  }

  /**
   * Pause active recording
   * @returns Promise<void>
   */
  async pauseRecording(): Promise<void> {
    return invoke('pause_recording');
  }

  /**
   * Resume paused recording
   * @returns Promise<void>
   */
  async resumeRecording(): Promise<void> {
    return invoke('resume_recording');
  }

  // Event Listeners

  /**
   * Listen for recording-started event
   * @param callback - Function to call when recording starts
   * @returns Promise that resolves to unlisten function
   */
  async onRecordingStarted(callback: (payload?: { session?: SessionRef }) => void): Promise<UnlistenFn> {
    return listen<{ session?: SessionRef }>('recording-started', event => callback(event.payload));
  }

  /**
   * Listen for recording-starting event (fires when start begins)
   * @param callback - Function to call when recording start begins
   * @returns Promise that resolves to unlisten function
   */
  async onRecordingStarting(callback: () => void): Promise<UnlistenFn> {
    return listen('recording-starting', callback);
  }

  /**
   * Listen for recording-stopped event (with metadata)
   * @param callback - Function to call when recording stops
   * @returns Promise that resolves to unlisten function
   */
  async onRecordingStopped(callback: (payload: RecordingStoppedPayload) => void): Promise<UnlistenFn> {
    return listen<RecordingStoppedPayload>('recording-stopped', (event) => {
      callback(event.payload);
    });
  }

  /**
   * Listen for recording-paused event
   * @param callback - Function to call when recording is paused
   * @returns Promise that resolves to unlisten function
   */
  async onRecordingPaused(callback: () => void): Promise<UnlistenFn> {
    return listen('recording-paused', callback);
  }

  /**
   * Listen for recording-resumed event
   * @param callback - Function to call when recording resumes
   * @returns Promise that resolves to unlisten function
   */
  async onRecordingResumed(callback: () => void): Promise<UnlistenFn> {
    return listen('recording-resumed', callback);
  }

  /**
   * Listen for chunk-drop-warning event (audio buffer overflow)
   * @param callback - Function to call when chunks are dropped
   * @returns Promise that resolves to unlisten function
   */
  async onChunkDropWarning(callback: (warning: string) => void): Promise<UnlistenFn> {
    return listen<string>('chunk-drop-warning', (event) => {
      callback(event.payload);
    });
  }

  /**
   * Listen for speech-detected event (VAD)
   * @param callback - Function to call when speech is detected
   * @returns Promise that resolves to unlisten function
   */
  async onSpeechDetected(callback: () => void): Promise<UnlistenFn> {
    return listen('speech-detected', callback);
  }

  /**
   * Listen for mic-device-switched event (mid-recording mic hot-swap succeeded)
   * @param callback - Function to call when the mic is switched to a new device
   * @returns Promise that resolves to unlisten function
   */
  async onMicDeviceSwitched(callback: (payload: { device_name: string; device_label?: string }) => void): Promise<UnlistenFn> {
    return listen<{ device_name: string; device_label?: string }>('mic-device-switched', (event) => {
      callback(event.payload);
    });
  }

  /**
   * Listen for mic-unavailable event (no usable microphone at recording start —
   * recording proceeds with system audio only)
   * @param callback - Function to call when no microphone is available
   * @returns Promise that resolves to unlisten function
   */
  async onMicUnavailable(callback: () => void): Promise<UnlistenFn> {
    return listen('mic-unavailable', () => {
      callback();
    });
  }

  /**
   * Listen for mic-swap-failed event (mid-recording mic hot-swap failed)
   * @param callback - Function to call when the mic swap fails
   * @returns Promise that resolves to unlisten function
   */
  async onMicSwapFailed(callback: (payload: { error: string; device_name: string; device_label?: string }) => void): Promise<UnlistenFn> {
    return listen<{ error: string; device_name: string; device_label?: string }>('mic-swap-failed', (event) => {
      callback(event.payload);
    });
  }

  /**
   * Listen for mic-recovery-exhausted event (mid-recording mic recovery gave up
   * after repeated failures)
   * @param callback - Function to call when mic recovery is exhausted
   * @returns Promise that resolves to unlisten function
   */
  async onMicRecoveryExhausted(callback: (payload: { device_name: string; device_label?: string }) => void): Promise<UnlistenFn> {
    return listen<{ device_name: string; device_label?: string }>('mic-recovery-exhausted', (event) => {
      callback(event.payload);
    });
  }
}

// Export singleton instance
export const recordingService = new RecordingService();
