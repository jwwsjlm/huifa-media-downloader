import { createContext, useContext, useReducer, type Dispatch, type ReactNode } from 'react';
import { Map as TaskMap } from 'immutable';
import { isPendingStatus } from './task';
import type { CoreEvent, DownloadOptions, Json, Media, Page, Settings, Snapshot, Task, TaskProgress, Tool } from './types';
import { version as buildVersion } from '../package.json';

interface ViewState { page: Page; urls: string; quality: string | null; taskSearch: string; taskStatus: string; taskSort: string; taskSelection: string; mediaSearch: string; mediaSelection: string; settingsDraft: Settings | null; optionsDraft: DownloadOptions | null; settingsTab: string; recoveryFor?: string }
export interface AppState { loaded: boolean; connected: boolean; version: string; tasks: TaskMap<string, Task>; taskIds: string[]; taskListVersion: number; activeTaskCount: number; pendingTaskCount: number; downloadSpeed: number; media: Record<string, Media>; mediaIds: string[]; mediaByTask: Record<string, string>; settings: Settings; tools: Tool[]; view: ViewState }
export const initialState: AppState = {
  loaded: false, connected: false, version: buildVersion, tasks: TaskMap<string, Task>(), taskIds: [], taskListVersion: 0, activeTaskCount: 0, pendingTaskCount: 0, downloadSpeed: 0, media: {}, mediaIds: [], mediaByTask: {}, settings: {}, tools: [],
  view: { page: /^\/mcp\/?$/.test(window.location.pathname) ? 'mcp' : 'downloads', urls: '', quality: null, taskSearch: '', taskStatus: 'all', taskSort: 'newest', taskSelection: '', mediaSearch: '', mediaSelection: '', settingsDraft: null, optionsDraft: null, settingsTab: 'downloads' },
};
export type Action = { type: 'added'; submitted: string; retry: string; existing?: string }
  | { type: 'snapshot'; snapshot: Snapshot } | { type: 'tasks.progress'; tasks: TaskProgress[] } | { type: 'event'; event: CoreEvent; ifTaskUnchanged?: Task; onlyIfTaskAbsent?: boolean } | { type: 'connection'; connected: boolean } | { type: 'view'; patch: Partial<ViewState> } | { type: 'setting'; key: string; value: Json } | { type: 'option'; key: string; value: DownloadOptions[string] } | { type: 'saved'; settings: Settings; submitted: Pick<ViewState, 'settingsDraft' | 'optionsDraft' | 'quality'>; ifSettingsUnchanged: Settings } | { type: 'cookie.saved'; id: string };
const active = (task?: Task): number => task && ['downloading', 'probing', 'processing'].includes(task.status) ? 1 : 0;
const pending = (task?: Task): number => task && isPendingStatus(task.status) ? 1 : 0;
// Add and remove whole bytes/s. Subtracting fractional readings left a tiny
// positive speed and a live sampling timer after the last download finished.
const speed = (task?: Task): number => task?.status === 'downloading' && typeof task.speed === 'number' && Number.isFinite(task.speed) && task.speed > 0 ? Math.round(task.speed) : 0;
export function reducer(state: AppState, action: Action): AppState {
  if (action.type === 'connection') return { ...state, connected: action.connected };
  if (action.type === 'view') return { ...state, view: { ...state.view, ...action.patch } };
  if (action.type === 'added') return { ...state, view: {
    ...state.view, urls: state.view.urls === action.submitted ? action.retry : state.view.urls,
    taskSelection: action.existing ?? state.view.taskSelection,
  } };
  if (action.type === 'setting') return { ...state, view: { ...state.view, settingsDraft: { ...(state.view.settingsDraft || state.settings), [action.key]: action.value } } };
  if (action.type === 'option') return { ...state, view: { ...state.view, optionsDraft: { ...(state.view.optionsDraft || state.settings.downloadOptions || {}), [action.key]: action.value } } };
  if (action.type === 'saved') return { ...state, settings: state.settings === action.ifSettingsUnchanged ? action.settings : state.settings, view: { ...state.view, settingsDraft: state.view.settingsDraft === action.submitted.settingsDraft ? null : state.view.settingsDraft, optionsDraft: state.view.optionsDraft === action.submitted.optionsDraft ? null : state.view.optionsDraft, quality: state.view.quality === action.submitted.quality ? null : state.view.quality } };
  if (action.type === 'cookie.saved') return { ...state, settings: { ...state.settings, downloadOptions: { ...state.settings.downloadOptions, cookieId: action.id } }, view: { ...state.view, optionsDraft: state.view.optionsDraft ? { ...state.view.optionsDraft, cookieId: action.id } : null } };
  if (action.type === 'snapshot') {
    // Store order separately so updates share all unaffected branches and never mutate old snapshots.
    const tasks = TaskMap<string, Task>(action.snapshot.tasks.map(task => [String(task.id), task] as const));
    const media = Object.fromEntries(action.snapshot.media.map(item => [String(item.id), item]));
    const taskIds = action.snapshot.tasks.map(task => String(task.id)); const mediaIds = action.snapshot.media.map(item => String(item.id));
    return { ...state, ...action.snapshot, tools: action.snapshot.tools ?? state.tools, tasks, taskIds, taskListVersion: state.taskListVersion + 1, activeTaskCount: action.snapshot.tasks.reduce((count, task) => count + active(task), 0), pendingTaskCount: action.snapshot.tasks.reduce((count, task) => count + pending(task), 0), downloadSpeed: action.snapshot.tasks.reduce((total, task) => total + speed(task), 0), media, mediaIds, mediaByTask: Object.fromEntries(action.snapshot.media.map(item => [item.taskId, item.id])), view: { ...state.view, taskSelection: tasks.has(state.view.taskSelection) ? state.view.taskSelection : '', mediaSelection: Object.hasOwn(media, state.view.mediaSelection) ? state.view.mediaSelection : mediaIds[0] || '' }, loaded: true, connected: true };
  }
  if (action.type === 'tasks.progress') {
    let downloadSpeed = state.downloadSpeed;
    const tasks = state.tasks.withMutations(batch => {
      for (const patch of action.tasks) {
        const previous = batch.get(patch.id); if (!previous) continue;
        const next = { ...previous, ...patch };
        batch.set(patch.id, next);
        downloadSpeed += speed(next) - speed(previous);
      }
    });
    return tasks === state.tasks ? state : { ...state, tasks, downloadSpeed: Math.max(0, downloadSpeed) };
  }
  const { kind, data } = action.event;
  if (kind === 'task.upsert') {
    const task = data as unknown as Task; const id = String(task.id);
    if (!id || id === 'undefined') return state;
    const previous = state.tasks.get(id);
    if (action.ifTaskUnchanged && previous !== action.ifTaskUnchanged) return state;
    if (action.onlyIfTaskAbsent && previous) return state;
    const next = { ...previous, ...task, id };
    const listChanged = !previous || Boolean(previous.destinationConflict) !== Boolean(next.destinationConflict)
      || (['title', 'url', 'status', 'createdAt'] as const).some(key => previous[key] !== next[key]);
    return { ...state, tasks: state.tasks.set(id, next), taskIds: previous ? state.taskIds : [...state.taskIds, id], taskListVersion: state.taskListVersion + Number(listChanged), activeTaskCount: state.activeTaskCount + active(next) - active(previous), pendingTaskCount: state.pendingTaskCount + pending(next) - pending(previous), downloadSpeed: Math.max(0, state.downloadSpeed + speed(next) - speed(previous)) };
  }
  if (kind === 'task.remove') {
    const id = typeof data === 'string' ? data : String((data as { id: string }).id);
    const previous = state.tasks.get(id);
    return { ...state, tasks: state.tasks.delete(id), taskIds: state.taskIds.filter(value => value !== id), taskListVersion: state.taskListVersion + 1, activeTaskCount: state.activeTaskCount - active(previous), pendingTaskCount: state.pendingTaskCount - pending(previous), downloadSpeed: Math.max(0, state.downloadSpeed - speed(previous)), view: state.view.taskSelection === id ? { ...state.view, taskSelection: '' } : state.view };
  }
  if (kind === 'media.upsert') {
    const item = data as unknown as Media; const id = String(item.id);
    const next = { ...state.media[id], ...item, id }; const mediaByTask = { ...state.mediaByTask };
    const previous = state.media[id];
    if (previous && previous.taskId !== next.taskId && mediaByTask[previous.taskId] === id) delete mediaByTask[previous.taskId];
    mediaByTask[next.taskId] = id;
    return { ...state, media: { ...state.media, [id]: next }, mediaIds: state.media[id] ? state.mediaIds : [...state.mediaIds, id], mediaByTask, view: state.view.mediaSelection ? state.view : { ...state.view, mediaSelection: id } };
  }
  if (kind === 'media.remove') {
    const id = String((data as { id: string }).id); const item = state.media[id];
    if (!item) return state;
    const media = { ...state.media }; delete media[id];
    const mediaByTask = { ...state.mediaByTask };
    if (mediaByTask[item.taskId] === id) delete mediaByTask[item.taskId];
    return { ...state, media, mediaIds: state.mediaIds.filter(value => value !== id), mediaByTask, view: state.view.mediaSelection === id ? { ...state.view, mediaSelection: '' } : state.view };
  }
  if (kind === 'settings.updated') {
    const settings = data as Settings;
    const changedCookie = settings.downloadOptions?.cookieId !== state.settings.downloadOptions?.cookieId;
    return { ...state, settings, view: changedCookie && state.view.optionsDraft ? { ...state.view, optionsDraft: { ...state.view.optionsDraft, cookieId: settings.downloadOptions?.cookieId ?? 'auto' } } : state.view };
  }
  if (kind === 'tools.updated') return { ...state, tools: Array.isArray(data) ? data as unknown as Tool[] : state.tools };
  return state;
}
const Context = createContext<{ state: AppState; dispatch: Dispatch<Action> } | null>(null);
export function AppProvider({ children }: { children: ReactNode }) { const [state, dispatch] = useReducer(reducer, initialState); return <Context.Provider value={{ state, dispatch }}>{children}</Context.Provider>; }
export function useApp() { const value = useContext(Context); if (!value) throw new Error('AppProvider is missing'); return value; }
