import fc from 'fast-check';
import { fireEvent, render } from '@testing-library/react';
import { expect, it } from 'vitest';
import { initialState, reducer } from './state';
import { taskList, taskProgress, mediaQuality, taskActions } from './task';
import { makeSnapshot, makeTask } from './test-fixtures';
import { VirtualList, virtualRange, ROW_HEIGHT } from './VirtualList';
import { downloadLinks } from './links';
import { translate } from './i18n';
import { recoveryFor } from './recovery';
import type { Task, TaskStatus } from './types';

const pending = ['queued', 'probing', 'downloading', 'waiting_processing', 'processing'] as const;
const completed = ['retained', 'completed'] as const;
const statuses = [...pending, ...completed, 'failed', 'processing_failed', 'cancelled', 'paused'] as const;
const status = fc.constantFrom(...statuses);
const id = fc.integer({ min: 0, max: 8 }).map(String);
const step = fc.record({
  kind: fc.constantFrom('upsert', 'upsert', 'remove', 'progress', 'restart', 'reply'), id, status,
  speed: fc.oneof(fc.integer({ min: -10, max: 1_000_000 }), fc.constant(null), fc.constant('—')),
  progress: fc.integer({ min: -5, max: 115 }), conflict: fc.boolean(),
});
const includes = (values: readonly string[], value: string) => values.includes(value);

it('leaves no residual speed or live graph after fractional per-stream rates stop', () => {
  fc.assert(fc.property(fc.array(fc.double({ min: 0.01, max: 2 ** 34, noNaN: true }), { minLength: 2, maxLength: 20 }), values => {
    let state = reducer(initialState, { type: 'snapshot', snapshot: makeSnapshot() });
    for (let i = 0; i < values.length; i++) {
      state = reducer(state, { type: 'tasks.progress', tasks: [{ id: i % 2 ? 'a' : 'b', speed: values[i] }] });
    }
    state = reducer(state, { type: 'event', event: { kind: 'task.remove', data: 'b' } });
    state = reducer(state, { type: 'event', event: { kind: 'task.upsert', data: { id: 'a', status: 'completed' } } });
    expect(state.downloadSpeed).toBe(0);
  }), { seed: 20261214, numRuns: 400 });
});

it('keeps the task index, counters, filters and old snapshots equivalent to ordered replay', () => {
  fc.assert(fc.property(fc.array(step, { minLength: 1, maxLength: 80 }), fc.constantFrom('all', 'active', ...statuses.filter(s => s !== 'retained')),
    fc.constantFrom('newest', 'oldest', 'title'), fc.constantFrom('', 'EVEN', '/3', 'absent'), (steps, filter, sort, search) => {
      const model = new Map<string, Task>();
      let state = initialState;
      for (const op of steps) {
        const { kind, id, status, speed, progress } = op;
        const old = state;
        const previous = model.get(id);
        if (kind === 'restart') {
          state = reducer(state, { type: 'snapshot', snapshot: { ...makeSnapshot(), tasks: [...model.values()] } });
        } else if (kind === 'remove') {
          model.delete(id);
          state = reducer(state, { type: 'event', event: { kind: 'task.remove', data: { id } } });
        } else if (kind === 'progress') {
          const patch = { id, speed, progress };
          if (previous) model.set(id, { ...previous, ...patch });
          state = reducer(state, { type: 'tasks.progress', tasks: [{ id, speed: 99 }, patch] });
          expect(state.taskIds).toBe(old.taskIds);
          expect(state.taskListVersion).toBe(old.taskListVersion);
        } else if (kind === 'reply') {
          // A completion or deletion won the race with a command issued against an older object.
          state = reducer(state, { type: 'event', event: { kind: 'task.upsert', data: { id, status: 'queued' } }, ifTaskUnchanged: makeTask(id) });
          expect(state).toBe(old);
        } else {
          const task = { ...makeTask(id, (Number(id) % 2 ? 'Odd' : 'Even') + id), status, speed, progress,
            destinationConflict: op.conflict ? { filename: id, files: [id] } : null, createdAt: '2026-01-0' + (Number(id) + 1) };
          model.set(id, task);
          state = reducer(state, { type: 'event', event: { kind: 'task.upsert', data: { ...task } } });
        }
        expect(old.tasks.get(id)).toEqual(previous);
        expect(state.tasks.get(id)).toEqual(model.get(id));
        expect(state.taskIds).toEqual([...model.keys()]);
        expect(state.tasks.size).toBe(model.size);
        const all = [...model.values()];
        expect(state.activeTaskCount).toBe(all.filter(t => ['probing', 'downloading', 'processing'].includes(t.status)).length);
        expect(state.pendingTaskCount).toBe(all.filter(t => includes(pending, t.status)).length);
        expect(state.downloadSpeed).toBe(all.reduce((n, t) => n + (t.status === 'downloading' && typeof t.speed === 'number' ? Math.max(0, t.speed) : 0), 0));
      }
      state = reducer(state, { type: 'view', patch: { taskStatus: filter, taskSearch: search, taskSort: sort } });
      const result = taskList(state);
      const matches = (status: TaskStatus) => filter === 'all' || (filter === 'active' ? includes(pending, status)
        : filter === 'completed' ? includes(completed, status) : status === filter);
      const expected = [...model.values()].filter(t => matches(t.status) && [t.title, t.url, t.id].some(s => s.toLowerCase().includes(search.toLowerCase())));
      expected.sort((a,b) => sort === 'title' ? a.title.localeCompare(b.title) : (Number(a.id) - Number(b.id)) * (sort === 'oldest' ? 1 : -1));
      expect(result.ids).toEqual(expected.map(t => t.id));
      expect(result.failures).toEqual(expected.filter(t => ['failed', 'processing_failed'].includes(t.status)).map(t => t.id));
      expect(result.categories.all).toBe(model.size);
      expect(result.conflicts).toEqual([...model.values()].filter(t => t.destinationConflict && ['failed', 'processing_failed'].includes(t.status)).map(t => t.id));
      expect(result.categories.active).toBe(state.pendingTaskCount);
      expect(result.completed).toBe(expected.filter(t => includes(completed, t.status)).length);
      expect(result.completed + result.unfinished).toBe(expected.length);
      expect(Object.values(result.counts).reduce((a,b) => a+b, 0)).toBe(result.unfinished);
    }), { seed: 3378, numRuns: 140 });
});

it('keeps completed and retained media final and exposes only applicable task controls', () => {
  fc.assert(fc.property(status, fc.integer(), fc.boolean(), (status, progress, stageIndeterminate) => {
    const task = { ...makeTask('x'), status, progress, stageProgress: progress, stageIndeterminate };
    const result = taskProgress(task);
    expect(result.value).toBeGreaterThanOrEqual(0);
    expect(result.value).toBeLessThanOrEqual(100);
    if (includes(completed, status)) expect(result).toEqual({ value: 100, indeterminate: false });
    const actions = taskActions(task, (_, en) => en).map(a => a.action);
    expect(actions.includes('pause')).toBe(includes(pending, status));
    expect(actions.includes('cancel')).toBe(includes(pending, status) || status === 'paused');
    expect(actions.includes('resume')).toBe(status === 'paused');
    expect(actions.includes('retry')).toBe(['failed', 'processing_failed', 'cancelled'].includes(status));
  }), { seed: 6742 });
});

it('shows the same actual quality for portrait and landscape at every generated resolution', () => {
  fc.assert(fc.property(fc.nat(16384), fc.nat(16384), (width, height) =>
    mediaQuality({ width, height }) === mediaQuality({ width: height, height: width })));
});

it('suggests only available recovery actions, without changing the task or exposing diagnostic text', () => {
  const en = (_zh: string, text: string) => text;
  fc.assert(fc.property(status, fc.boolean(), fc.constantFrom('assets' as const, 'media' as const),
    fc.constantFrom('HTTP Error 403', 'HTTP Error 429', 'disk full', 'Requirements unmet: video=1080p', 'Connection reset',
      'GPU compression failed', 'source changed', 'HTTP Error 416', 'HTTP Error 404', 'Unknown failure'),
    (status, conversion, kind, error) => {
      const task = Object.freeze({ ...makeTask('item'), status, conversion, kind, error: error + ' at local-diagnostic-path' });
      const guide = recoveryFor(task, en);
      expect(!!guide).toBe(status === 'failed' || status === 'processing_failed');
      const controls = taskActions(task, en).map(c => c.action);
      if (conversion || kind === 'assets') {
        expect(controls).not.toContain('configure');
        expect(controls).not.toContain('retryCurrent');
      }
      if (guide) {
        expect([...controls, 'downloads', 'tools', 'network', 'newLink', 'logs']).toContain(guide.action);
        expect(guide.message).not.toContain('local-diagnostic-path');
      }
    }), { seed: 20261214, numRuns: 700 });
});

it('never keeps a stale media selection when a resync drops the selected file', () => {
  fc.assert(fc.property(fc.uniqueArray(id), id, (ids, selected) => {
    const media = ids.map(id => ({ id, title: id, taskId: id, filename: id, size: 1, duration: 0 }));
    const before = reducer(initialState, { type: 'view', patch: { mediaSelection: selected } });
    const after = reducer(before, { type: 'snapshot', snapshot: { ...makeSnapshot(), media } });
    expect(after.view.mediaSelection).toBe(ids.includes(selected) ? selected : ids[0] ?? '');
  }));
});

it('keeps DOM rows still between virtual window boundaries during fine scrolling', () => {
  const ids = Array.from({ length: 2500 }, (_, i) => String(i));
  let renders = 0;
  const view = render(<VirtualList ids={ids} selected="" onSelect={() => {}} label="Fine scroll" scrollKey="pixel-scroll"
    renderRow={id => { renders++; return id; }} />);
  const list = view.getByRole('listbox');
  const initial = renders;
  for (let i = 1; i <= 20; i++) fireEvent.scroll(list, { target: { scrollTop: i } });
  expect(renders).toBe(initial);
  fireEvent.scroll(list, { target: { scrollTop: 50 * ROW_HEIGHT } });
  expect(view.getByText('50')).toBeTruthy();
  expect(view.queryByText('0')).toBeNull();
  expect(renders - initial).toBeLessThan(24);
});

it('agrees on visible row identity, highlight and ARIA selection across reorderings and filtering', () => {
  fc.assert(fc.property(fc.uniqueArray(id), fc.uniqueArray(id), id, (ids, selected, focus) => {
    const props = { selected: focus, selection: selected, onSelectionChange() {}, onSelect() {}, renderRow: (id: string) => id, label: 'Queue', scrollKey: 'property' };
    const list = render(<VirtualList {...props} ids={ids}/>);
    try {
      for (const order of [ids, [...ids].reverse(), ids.slice(1)]) {
        list.rerender(<VirtualList {...props} ids={order}/>);
        const rows = [...list.container.querySelectorAll('[role=option]')];
        expect(rows.map(row => row.textContent)).toEqual(order);
        const matches = order.filter(id => selected.includes(id));
        for (const selector of ['.selected', '[aria-selected=true]']) {
          expect(rows.filter(row => row.matches(selector)).map(row => row.textContent)).toEqual(matches);
        }
      }
    } finally { list.unmount(); }
  }), { seed: 442879, numRuns: 40 });
});

it('bounds the virtual window by viewport rows plus at most nine extra rows', () => {
  fc.assert(fc.property(fc.nat(1000000), fc.integer(), fc.nat(4096), (n, top, h) => {
    const [start, end] = virtualRange(n, top, h);
    return 0 <= start && start <= end && end <= n && end - start <= Math.ceil(Math.max(ROW_HEIGHT,h)/ROW_HEIGHT) + 9;
  }));
});

it('shows all remaining rows immediately after a deep scroll and a filter reduction', () => {
  fc.assert(fc.property(fc.integer({ min: 20, max: 600 }), fc.integer({ min: 1, max: 6 }), (offset, remaining) => {
    const ids = Array.from({ length: offset + 10 }, (_, i) => String(i));
    const props = { selected: '0', onSelect() {}, renderRow: (id: string) => id, label: 'Filtered', scrollKey: 'filtered' };
    const list = render(<VirtualList {...props} ids={ids}/>);
    try {
      const box = list.getByRole('listbox');
      fireEvent.scroll(box, { target: { scrollTop: offset * ROW_HEIGHT } });
      const filtered = ids.slice(0, remaining);
      list.rerender(<VirtualList {...props} ids={filtered}/>);
      expect(list.getAllByRole('option').map(row => row.textContent)).toEqual(filtered);
    } finally { list.unmount(); }
  }), { seed: 442879, numRuns: 20 });
});

it('uses the supplied fallback for labels inherited from the JavaScript object prototype', () => {
  for (const label of Object.getOwnPropertyNames(Object.prototype)) {
    expect(translate('zh-CN', '原文', label)).toBe('原文');
    expect(translate('en-US', '原文', label)).toBe(label);
  }
});

it('updates only the submitted draft and keeps existing task selection independent of later edits', () => {
  fc.assert(fc.property(fc.string(), fc.option(fc.string()), fc.string(), fc.option(id), (submitted, edit, retry, existing) => {
    const before = reducer(initialState, { type: 'view', patch: { urls: edit ?? submitted, taskSelection: 'old' } });
    const after = reducer(before, { type: 'added', submitted, retry, existing: existing ?? undefined });
    expect(after.view.urls).toBe(edit === null || edit === submitted ? retry : edit);
    expect(after.view.taskSelection).toBe(existing ?? 'old');
    expect(before.view.urls).toBe(edit ?? submitted);
  }));
});

it('keeps first occurrence order when URLs from a collection are pasted more than once', () => {
  fc.assert(fc.property(fc.array(id, {minLength: 1}), fc.constantFrom(' ', '\n', '\t', '， '), (ids, separator) => {
    const urls = ids.map(id => `https://example.test/${id}`);
    expect(downloadLinks([...urls, ...urls].join(separator))).toEqual([...new Set(urls)]);
  }));
});
