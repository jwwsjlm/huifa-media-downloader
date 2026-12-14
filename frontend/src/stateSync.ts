import type { Dispatch } from 'react';
import type { Action } from './state';
import type { RequestOptions } from './transport';
import type { CoreEvent, Snapshot, StateSync, Task, TaskProgress } from './types';

export const PROGRESS_INTERVAL_MS = 50;
export const MAX_BUFFERED_EVENTS = 1024;
export const MAX_BUFFERED_EVENT_BYTES = 4 * 1024 * 1024;
const progressFields = new Set(['progress', 'stageProgress', 'stageIndeterminate', 'speed', 'eta', 'downloadedBytes', 'totalBytes', 'totalBytesEstimated']);
const revisionOf = (value: number | undefined): number | null => Number.isSafeInteger(value) && value! >= 0 ? value! : null;
type SyncHost = {
  command<T>(command: string, args?: unknown, options?: RequestOptions): Promise<T>;
  subscribe(listener: (event: CoreEvent) => void, connection: (connected: boolean) => void): Promise<() => void>;
};
type Options = {
  host: SyncHost; dispatch: Dispatch<Action>; getTask: (id: string) => Task | undefined; shouldPoll: () => boolean;
  onRecovered?: (error: unknown) => void;
  onSnapshot: (snapshot: Snapshot, signal: AbortSignal) => void; onEvent: (event: CoreEvent) => void; onBufferedEvent?: (event: CoreEvent) => void; onError: (reason: unknown) => void;
};
export type StateSyncController = { dispose: () => void; refresh: () => Promise<void> };

/** One state request at a time; revision gaps are repaired before later events
 * are applied. Only progress is coalesced. Hidden windows keep the slower cadence. */
export function startStateSync(options: Options): StateSyncController {
  const { host, dispatch } = options;
  const lifetime = new AbortController();
  let disposed = false; let loaded = false; let buffering = true; let cursor: number | null = null;
  let epoch: string | undefined;
  let connectionState: boolean | null = null;
  let needsSnapshot = true; let recoveryRequested = false; let requesting: Promise<void> | null = null;
  let reconcileRequired = false;
  let retryAt = 0, retryDelay = 2000;
  let reportedFailure: unknown;
  let unlisten: (() => void) | undefined; let subscribing = false; let progressTimer: ReturnType<typeof setTimeout> | undefined;
  let bufferedBytes = 0;
  const knownTasks = new Map<string, Task>();
  const buffered: CoreEvent[] = []; const progress = new Map<string, TaskProgress>();
  const foreign = (event: CoreEvent) => epoch && event.epoch && event.epoch !== epoch;
  const resetHistory = () => {
    buffered.length = 0; bufferedBytes = 0;
    needsSnapshot = true; buffering = true; recoveryRequested = false;
  };

  const flushProgress = () => {
    if (progressTimer !== undefined) clearTimeout(progressTimer); progressTimer = undefined;
    if (!progress.size) return;
    dispatch({ type: 'tasks.progress', tasks: [...progress.values()] }); progress.clear();
  };
  const deliver = (event: CoreEvent) => {
    options.onEvent(event);
    if (event.kind === 'task.upsert') {
      const patch = event.data as unknown as Partial<Task> & { id: string }; const id = String(patch.id);
      const previous = knownTasks.get(id) || options.getTask(id);
      const pureProgress = previous && Object.entries(patch).every(([key, value]) => {
        if (key === 'id' || progressFields.has(key)) return true;
        const before = previous[key as keyof Task];
        return before === value || typeof value === 'object' && JSON.stringify(before) === JSON.stringify(value);
      });
      knownTasks.set(id, { ...previous, ...patch, id } as Task);
      if (pureProgress) {
        const values = Object.fromEntries(Object.entries(patch).filter(([key]) => progressFields.has(key)));
        progress.set(id, { ...progress.get(id), ...values, id });
        if (progress.size >= MAX_BUFFERED_EVENTS) flushProgress();
        else progressTimer ??= setTimeout(flushProgress, document.hidden ? 200 : PROGRESS_INTERVAL_MS);
        return;
      }
    }
    flushProgress();
    if (event.kind === 'task.remove') knownTasks.delete(typeof event.data === 'string' ? event.data : String((event.data as { id: string }).id));
    dispatch({ type: 'event', event });
  };
  const buffer = (event: CoreEvent) => {
    if (needsSnapshot) return;
    const bytes = JSON.stringify(event).length * 2;
    if (buffered.length >= MAX_BUFFERED_EVENTS || bufferedBytes + bytes > MAX_BUFFERED_EVENT_BYTES) {
      // Once history was discarded, only a new snapshot may establish a cursor.
      return resetHistory();
    }
    buffered.push(event); bufferedBytes += bytes;
  };
  const accept = (event: CoreEvent): boolean => {
    if (foreign(event)) return false;
    const revision = revisionOf(event.revision);
    if (revision !== null && cursor !== null) {
      if (revision <= cursor) return true;
      if (revision !== cursor + 1) return false;
      cursor = revision;
    }
    deliver(event); return true;
  };
  const drain = () => {
    if (needsSnapshot) return;
    const pending = buffered.splice(0); bufferedBytes = 0;
    if (pending.every(event => revisionOf(event.revision) !== null)) pending.sort((a, b) => a.revision! - b.revision!);
    buffering = false;
    for (const event of pending) {
      if (buffering || !accept(event)) { buffering = true; buffer(event); recoveryRequested = true; }
    }
  };
  const sync = (full = false): Promise<void> => {
    if (disposed) return Promise.resolve();
    if (full) { needsSnapshot = true; buffering = true; flushProgress(); }
    if (requesting) return requesting;
    const snapshotRequest = needsSnapshot || !loaded || cursor === null;
    needsSnapshot = false; recoveryRequested = false;
    if (snapshotRequest) buffering = true;
    requesting = (async () => {
      let followUp = false, failed = false;
      try {
        if (snapshotRequest) {
          const snapshot = await host.command<Snapshot>('snapshot', { includeTools: false }, { signal: lifetime.signal, timeoutMs: 10000 });
          if (disposed) return;
          progress.clear();
          knownTasks.clear();
          for (const task of snapshot.tasks) knownTasks.set(task.id, task);
          cursor = revisionOf(snapshot.revision); epoch = snapshot.epoch; loaded = true;
          reconcileRequired = cursor !== null;
          dispatch({ type: 'snapshot', snapshot }); options.onSnapshot(snapshot, lifetime.signal);
        } else {
          const since = cursor!;
          const result = await host.command<StateSync>('state.sync', epoch ? { since, epoch } : { since }, { signal: lifetime.signal, timeoutMs: 10000 });
          if (disposed) return;
          if (result.reset || revisionOf(result.revision) === null || result.revision < since || !Array.isArray(result.events)) return resetHistory();
          for (const event of result.events) {
            if (!accept(event)) return resetHistory();
          }
          if (cursor !== null && result.revision > cursor) return resetHistory();
          reconcileRequired = false;
        }
        if (retryAt) options.onRecovered?.(reportedFailure);
        retryAt = 0; retryDelay = 2000; reportedFailure = undefined;
        recoveryRequested = false; drain();
        // A gap still present after reconciliation cannot be closed by replaying
        // the same frames. The next snapshot and its suffix supersede them.
        if (!snapshotRequest && recoveryRequested) resetHistory();
        followUp = reconcileRequired;
      } catch (reason) {
        failed = true;
        if (!disposed) {
          // Recovery requested during the first in-flight read (e.g. buffer
          // overflow) gets one immediate replacement, then normal backoff.
          followUp = !retryAt && (needsSnapshot || recoveryRequested);
          if (!retryAt) { reportedFailure = reason; options.onError(reason); }
          retryAt = performance.now() + retryDelay;
          retryDelay = Math.min(retryDelay * 2, 16_000);
          if (snapshotRequest) needsSnapshot = true;
        }
      } finally {
        requesting = null;
        if (!disposed && (followUp || !failed && (needsSnapshot || recoveryRequested))) void sync();
      }
    })();
    return requesting;
  };
  const receive = (event: CoreEvent) => {
    if (disposed) return;
    if (event.kind === 'snapshot.required' || event.kind === 'host.resync') { void sync(true); return; }
    if (event.kind === 'host.error') { options.onError((event.data as { message: string }).message); return; }
    if (!buffering && accept(event)) return;
    if (loaded && !foreign(event)) options.onBufferedEvent?.(event);
    if (buffering) return buffer(event);
    buffering = true; recoveryRequested = true; buffer(event); void sync();
  };
  const reconcile = () => { if (!disposed && document.visibilityState === 'visible') void sync(); };
  const subscribe = async () => {
    if (disposed || unlisten || subscribing) return;
    subscribing = true;
    try {
      const cleanup = await host.subscribe(receive, connected => {
        if (disposed) return;
        const reconnected = connected && connectionState === false && Boolean(unlisten); connectionState = connected;
        dispatch({ type: 'connection', connected });
        if (reconnected && loaded) void sync(true);
      });
      if (disposed) { cleanup(); return; }
      unlisten = cleanup;
      await sync(true);
    } catch (reason) {
      if (!disposed) { connectionState = false; dispatch({ type: 'connection', connected: false }); options.onError(reason); void sync(); }
    } finally { subscribing = false; }
  };
  const timer = setInterval(() => {
    if (performance.now() < retryAt) return;
    if (!unlisten) void subscribe();
    if (retryAt || !loaded || buffering || reconcileRequired || connectionState !== true || options.shouldPoll()) reconcile();
  }, 2000);
  window.addEventListener('online', reconcile);
  window.addEventListener('focus', reconcile); document.addEventListener('visibilitychange', reconcile);
  void subscribe();
  const dispose = () => {
    disposed = true; lifetime.abort(); unlisten?.();
    clearInterval(timer); if (progressTimer !== undefined) clearTimeout(progressTimer);
    progress.clear(); buffered.length = 0; bufferedBytes = 0; knownTasks.clear();
    window.removeEventListener('focus', reconcile); document.removeEventListener('visibilitychange', reconcile);
    window.removeEventListener('online', reconcile);
  };
  return { dispose, refresh: async () => { await sync(true); while (requesting && !disposed) await requesting; } };
}
