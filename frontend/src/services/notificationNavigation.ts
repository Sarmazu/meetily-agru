import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

export type NotificationNavigation = { request_id: string; meeting_id: string };
/** Events are wakeups; native retains each request until confirmed delivery. */
export async function connectNotificationNavigation(
  navigate: (url: string) => void | Promise<void>,
  reportError: (message: string) => void,
): Promise<() => void> {
  let disposed = false;
  let running = false;
  let requested = false;
  let failures = 0;
  let delivered: string | undefined;
  let retry: ReturnType<typeof setTimeout> | undefined;
  const scheduleRetry = () => {
    if (disposed || retry || failures >= 3) return;
    const delay = [100, 500, 1000][failures++];
    retry = setTimeout(() => { retry = undefined; requested = true; void reconcile(); }, delay);
  };
  const reconcile = async () => {
    if (running || disposed) return;
    running = true;
    try {
      while (requested && !disposed) {
        requested = false;
        try {
          const request = await invoke<NotificationNavigation | null>('pending_notification_navigation');
          if (disposed || !request) continue;
          if (!/^[A-Za-z0-9_-]{1,128}$/.test(request.meeting_id) || !request.request_id) {
            reportError('The notification contains an invalid meeting reference.');
            continue; // Permanent malformed payload: wait for an external wakeup.
          }
          if (delivered !== request.request_id) {
            await navigate(`/meeting-details?id=${encodeURIComponent(request.meeting_id)}`);
            if (disposed) continue;
            delivered = request.request_id;
          }
          const acknowledged = await invoke<boolean>('acknowledge_notification_navigation', { requestId: request.request_id });
          if (!acknowledged) throw new Error('Notification delivery was not acknowledged.');
          failures = 0;
          if (retry) { clearTimeout(retry); retry = undefined; }
          requested = true; // Drain the next queued request.
        } catch (error) {
          if (disposed) continue;
          if (String(error) !== 'database_not_ready') reportError(String(error));
          scheduleRetry();
          // An event received during either await remains requested, including
          // null/error responses. Retries are bounded when no event arrives.
        }
      }
    } finally { running = false; }
  };
  const wake = () => {
    if (disposed) return;
    failures = 0;
    if (retry) { clearTimeout(retry); retry = undefined; }
    requested = true;
    void reconcile();
  };
  const stop = await listen('notification-navigation-ready', wake);
  wake();
  return () => { disposed = true; if (retry) clearTimeout(retry); stop(); };
}
