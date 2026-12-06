'use client';

import React, { useEffect, useRef } from 'react';
import { useRouter } from 'next/navigation';
import { toast } from 'sonner';
import { connectNotificationNavigation } from '@/services/notificationNavigation';
import { listen } from '@tauri-apps/api/event';
import { useRecordingStop } from '@/hooks/useRecordingStop';
import { indexedDBService } from '@/services/indexedDBService';
import { recordingService, type CleanupOperation, type AutorecordSnapshot } from '@/services/recordingService';

/** The application's existing and only post-processing listener. Events are
 * hints; the native snapshot retains the complete save operation for remount. */
export function RecordingPostProcessingProvider({ children }: { children: React.ReactNode }) {
  const router = useRouter();
  useEffect(() => {
    let disposed = false;
    let cleanup: (() => void) | undefined;
    let cancelRoute: (() => void) | undefined;
    const navigate = (url: string) => new Promise<void>((resolve, reject) => {
      if (disposed) { reject(new Error('Navigation listener disposed.')); return; }
      const expected = new URL(url, window.location.href);
      router.push(url);
      let elapsed = 0;
      const timer = setInterval(() => {
        elapsed += 50;
        if (window.location.pathname === expected.pathname &&
            new URLSearchParams(window.location.search).get('id') === expected.searchParams.get('id')) {
          clearInterval(timer); cancelRoute = undefined; resolve();
        } else if (elapsed >= 5000) {
          clearInterval(timer); cancelRoute = undefined; reject(new Error('Meeting navigation was not confirmed.'));
        }
      }, 50);
      cancelRoute = () => { clearInterval(timer); reject(new Error('Navigation listener disposed.')); };
    });
    void connectNotificationNavigation(navigate, message => toast.error(message))
      .then(stop => { if (disposed) stop(); else cleanup = stop; })
      .catch(error => console.error('Notification navigation unavailable:', error));
    return () => { disposed = true; cleanup?.(); cancelRoute?.(); };
  }, [router]);
  const { handleRecordingStop } = useRecordingStop(() => {}, () => {});
  const handler = useRef(handleRecordingStop);
  handler.current = handleRecordingStop;

  useEffect(() => {
    let disposed = false;
    let ready = false;
    let runtime: string | undefined;
    let sequence = BigInt(-1);
    let unlisteners: (() => void)[] = [];
    const buffered: AutorecordSnapshot[] = [];
    const cleanupAttempts = new Set<string>();
    const cleanupWork = new Map<string, Promise<void>>();
    const runCleanupOnce = (key: string, work: () => Promise<void>): Promise<void> => {
      const running = cleanupWork.get(key);
      if (running) return running;
      const pending = Promise.resolve().then(work).finally(() => {
        if (cleanupWork.get(key) === pending) cleanupWork.delete(key);
      });
      cleanupWork.set(key, pending);
      return pending;
    };
    let processing: Promise<void> = Promise.resolve();
    const performCleanup = async (operation: CleanupOperation, retryNative = false): Promise<void> => {
      try {
        if (disposed) return;
        if (retryNative) await recordingService.retryCleanup(operation.payload.session, operation.payload.operation_id);
        await indexedDBService.discardSession(operation.payload.indexeddb_recovery_ref);
        if (disposed) return; // Unmounted frontend must not claim an acknowledgement.
        await recordingService.acknowledgeCleanup(operation);
        const result = await recordingService.snapshot();
        if (result.last_outcome?.outcome === 'discarded' && result.last_outcome.session.session_id === operation.payload.session.session_id) {
          toast.info('Automatic recording cancelled. Nothing was saved.');
        } else if (result.pending_ack?.kind === 'cleanup') {
          toast.error('Recording cleanup is pending. Starting another recording is blocked.', {
            action: { label: 'Retry cleanup', onClick: () => { void clean(operation, true); } }, duration: Infinity,
          });
        }
      } catch (error) {
        try { if (!disposed) await recordingService.acknowledgeCleanup(operation, true); } catch { /* Retain the durable intent. */ }
        if (disposed) return;
        toast.error('Recording cleanup could not finish. Starting another recording is blocked.', {
          action: { label: 'Retry cleanup', onClick: () => { void clean(operation, true); } }, duration: Infinity,
        });
        console.error('Recording cleanup remains pending:', error);
      }
    };
    const clean = (operation: CleanupOperation, retryNative = false): Promise<void> =>
      runCleanupOnce(operation.runtime_id + ':' + operation.payload.operation_id,
        () => performCleanup(operation, retryNative));
    const retryUnpersisted = (runtimeId: string, session: CleanupOperation['payload']['session'], operationId: string): Promise<void> =>
      runCleanupOnce(runtimeId + ':' + operationId, async () => {
        try {
          if (disposed) return;
          await recordingService.retryCleanup(session, operationId);
          const value = await recordingService.snapshot();
          if (disposed) return;
          if (value.pending_ack?.kind === 'cleanup' && value.pending_ack.payload.operation_id === operationId) {
            await performCleanup({ runtime_id: value.runtime_id, payload: value.pending_ack.payload });
          } else apply(value, true, true);
        } catch (error) {
          if (disposed) return;
          toast.error('Recording cancellation could not finish. Starting another recording is blocked.', {
            action: { label: 'Retry cleanup', onClick: () => { void retryUnpersisted(runtimeId, session, operationId); } },
            duration: Infinity,
          });
          console.error('Cleanup retry failed:', error);
        }
      });
    const apply = (snapshot: AutorecordSnapshot, replayFailure = false, authoritative = false) => {
      if (disposed || snapshot.version !== 1 || !/^\d+$/.test(snapshot.sequence)) return;
      if (runtime !== snapshot.runtime_id) {
        if (runtime && !authoritative) return;
        runtime = snapshot.runtime_id; sequence = BigInt(-1); cleanupAttempts.clear();
      }
      const next = BigInt(snapshot.sequence);
      if (next <= sequence) return;
      sequence = next;
      if (snapshot.pending_ack?.kind === 'cleanup') {
        const operation = { runtime_id: snapshot.runtime_id, payload: snapshot.pending_ack.payload };
        // A failure ack advances sequence but must not create an automatic retry loop.
        if (cleanupAttempts.has(operation.payload.operation_id) && !replayFailure) return;
        cleanupAttempts.add(operation.payload.operation_id);
        processing = processing.then(async () => { if (!disposed) await clean(operation); });
      } else if (snapshot.terminal_intent?.kind === 'discard' && snapshot.session) {
        const session = snapshot.session;
        const operation = snapshot.terminal_intent.operation_id;
        toast.error('Recording cancellation is pending. Starting another recording is blocked.', {
          action: { label: 'Retry cleanup', onClick: () => { void retryUnpersisted(snapshot.runtime_id, session, operation); } }, duration: Infinity,
        });
      }
      if (snapshot.pending_ack?.kind === 'save'  && (snapshot.phase !== 'retryable_save_failure' || replayFailure)) {
        const operation = { runtime_id: snapshot.runtime_id, payload: snapshot.pending_ack.payload };
        processing = processing.then(async () => {
          if (!disposed) await handler.current(true, operation);
        }).catch(error => console.error('Pending recording save failed:', error));
      }
    };
    let reconcileInFlight = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    let retries = 0;
    const reconcile = async () => {
      if (disposed || reconcileInFlight) return;
      reconcileInFlight = true;
      try {
        const snapshot = await recordingService.snapshot();
        if (disposed) return;
        apply(snapshot, !ready, true);
        ready = true;
        retries = 0;
        if (retryTimer) { clearTimeout(retryTimer); retryTimer = undefined; }
        buffered.splice(0).forEach(item => apply(item));
      } catch (error) {
        console.error('Could not restore recording post-processing:', error);
        if (!disposed && retries++ < 3 && !retryTimer) {
          retryTimer = setTimeout(() => { retryTimer = undefined; void reconcile(); }, 1000);
        }
      } finally { reconcileInFlight = false; }
    };
    const setup = async () => {
      try {
        const native = await listen<AutorecordSnapshot>('autorecord_event_v1', event => {
          if (!ready) {
            if (buffered.length === 64) buffered.shift();
            buffered.push(event.payload);
            retries = 0;
            void reconcile();
          } else {
            // Sequence gaps or runtime changes require authoritative reconciliation.
            if (event.payload.runtime_id !== runtime || BigInt(event.payload.sequence) > sequence + BigInt(1)) {
              void reconcile();
            } else apply(event.payload);
          }
        });
        if (disposed) { native(); return; }
        unlisteners.push(native);
        const legacy = await listen<boolean>('recording-stop-complete', event => {
          void handler.current(event.payload);
        });
        if (disposed) { legacy(); return; }
        unlisteners.push(legacy);
        await reconcile();
      } catch (error) {
        console.error('Could not restore recording post-processing:', error);
      }
    };
    void setup();
    return () => { disposed = true; if (retryTimer) clearTimeout(retryTimer); buffered.length = 0; unlisteners.forEach(unlisten => unlisten()); };
  }, []);

  return <>{children}</>;
}
