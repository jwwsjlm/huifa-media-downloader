import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import fc from 'fast-check';
import { AddDialog, queueDownloads } from './AddDialog';
import { makeAddReport } from './test-fixtures';
import type { DownloadOptions } from './types';

const command = vi.hoisted(() => vi.fn());
vi.mock('./transport', () => ({ host: { command } }));
beforeEach(() => { command.mockReset(); });

it('shows queueing progress and reports a failed addition of an identified item', async () => {
  let failAdd!: (reason: Error) => void;
  command.mockImplementation(() => new Promise((_resolve, reject) => { failAdd = reject; }));
  const options = { contentMode: 'video', quality: 'best', sourceVideoCodec: 'auto' };
  const added = vi.fn();
  const url = 'https://example.invalid/video';
  render(<AddDialog urls={[url]} initialEntries={[{ url, title: 'Demo video' }]} selectItems options={options} t={(_zh, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
  fireEvent.click(screen.getByRole('button', { name: 'Download selected items' }));
  expect((screen.getByRole('button', { name: 'Adding to queue…' }) as HTMLButtonElement).disabled).toBe(true);
  expect(command).toHaveBeenCalledWith('tasks.add', { urls: ['https://example.invalid/video'], options: { ...options, cookieId: 'auto', fragmentConcurrent: 4, skipUnavailableSubtitles: true, collectionMode: 'single' }, report: true });
  await act(async () => failAdd(new Error('Queue unavailable')));
  expect(added).toHaveBeenCalledWith(expect.objectContaining({ results: [], issues: [{ url: 'https://example.invalid/video', error: 'Error: Queue unavailable' }] }));
});

it.each([0, 1, 2])('reports only the failed entry at position %i and preserves the order of successful additions', async failed => {
  const urls = ['https://example.invalid/one', 'https://example.invalid/two', 'https://example.invalid/three']; const added = vi.fn();
  command.mockImplementation(async (name, { plans }) => {
    if (name !== 'tasks.add') return true;
    return {
      ...makeAddReport(plans.filter((_: unknown, index: number) => index !== failed).map(({ url }: { url: string }) => url)),
      issues: [{ url: plans[failed].url, error: 'Queue unavailable' }],
    };
  });
  render(<AddDialog urls={urls} initialEntries={urls.map(url => ({ url, title: url }))} selectItems options={{ contentMode: 'video' }} t={(_zh, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
  fireEvent.click(await screen.findByRole('button', { name: 'Download selected items' }));
  await waitFor(() => expect(added).toHaveBeenCalled());
  expect(added).toHaveBeenCalledOnce();
  expect(added.mock.calls[0][0].ids).toEqual(urls.filter((_, index) => index !== failed));
  expect(added.mock.calls[0][0].issues).toEqual([{ url: urls[failed], error: 'Queue unavailable' }]);
  expect(command).toHaveBeenCalledExactlyOnceWith('tasks.add', {
    plans: urls.map(url => ({ url, options: expect.objectContaining({ collectionMode: 'single' }) })),
    requestId: expect.any(String),
  });
});

it('keeps collection checks through search, sorting and filtering and admits only available items in source order', async () => {
  await fc.assert(fc.asyncProperty(fc.array(fc.boolean(), { minLength: 2, maxLength: 7 }),
    fc.constantFrom('source', 'title', 'duration'), async (flags, sort) => {
      const selected = flags.map((checked, i) => checked || i === flags.length - 1);
      const entries = selected.map((_, i) => ({ title: 'Row ' + (9-i), duration: i, url: 'https://example.test/' + i, available: i !== 0 }));
      const urls = entries.map(entry => entry.url);
      const expected = urls.filter((_, i) => i > 0 && selected[i]);
      const added = vi.fn();
      command.mockClear().mockImplementation(async (_name, args) => makeAddReport(args.urls ?? args.plans.map((p: { url: string }) => p.url)));
      const view = render(<AddDialog urls={urls} initialEntries={entries} selectItems options={{}} t={(_zh, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
      try {
        for (const [i, entry] of entries.entries()) {
          const check = view.getByRole('checkbox', { name: 'Select ' + entry.title }) as HTMLInputElement;
          expect(check.disabled).toBe(i === 0);
          if (i && !selected[i]) fireEvent.click(check);
        }
        const change = (name: string, value: string) => fireEvent.change(view.getByLabelText(name), { target: { value } });
        change('Filter items', 'selected'); change('Collection sort', sort);
        const order = sort === 'source' ? expected : [...expected].reverse();
        expect(view.getAllByRole('option').filter(row => row.hasAttribute('aria-posinset')).map(row => row.querySelector('small')?.textContent)).toEqual(order);
        change('Search collection', 'NO-MATCH');
        expect(view.queryByRole('listbox')).toBeNull();
        change('Search collection', 'rOW');
        expect(view.getAllByRole('checkbox').length).toBe(expected.length);
        fireEvent.click(view.getByRole('button', { name: 'Download selected items' }));
        await waitFor(() => expect(added).toHaveBeenCalledOnce());
        expect(added.mock.calls[0][0].ids).toEqual(expected);
        expect(command).toHaveBeenCalledOnce();
      } finally { view.unmount(); }
    }), { seed: 195531, numRuns: 12 });
});

it('cancels the active queue request and reports the items already admitted', async () => {
  const urls = ['https://example.invalid/one', 'https://example.invalid/two'];
  const added = vi.fn();
  let finish!: (value: unknown) => void;
  command.mockImplementation(async name => name === 'tasks.add' ? new Promise(resolve => { finish = resolve; }) : true);
  render(<AddDialog urls={urls} initialEntries={urls.map(url => ({ url, title: url }))} selectItems options={{ contentMode: 'video' }} t={(_zh, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
  fireEvent.click(screen.getByRole('button', { name: 'Download selected items' }));
  const { requestId } = command.mock.calls[0][1];
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(command).toHaveBeenCalledWith('probe.cancel', { id: requestId, pendingBatch: true });
  await act(async () => finish({ ...makeAddReport([urls[0]]), cancelled: true }));
  expect(added).toHaveBeenCalledExactlyOnceWith({ ...makeAddReport([urls[0]]), issues: [], cancelled: true });
});

it.each([false, true])('keeps admission order across requests with long UTF-8 options %s', async longOptions => {
  const count = longOptions ? 10 : 1001;
  const urls = Array.from({ length: count }, (_, index) => `https://example.invalid/${index}`);
  const size = new TextEncoder();
  command.mockImplementation(async (_name, args) => {
    expect(args.requestId).toBe('batch');
    expect(args.plans.length).toBeLessThanOrEqual(1000);
    expect(size.encode(JSON.stringify({ command: 'tasks.add', args })).length).toBeLessThanOrEqual(2 * 1024 * 1024);
    return makeAddReport(args.plans.map(({ url }: { url: string }) => url));
  });
  const options: DownloadOptions = longOptions ? { filenameTemplate: '测'.repeat(90_000) } : {};
  const report = await queueDownloads(urls.map(url => ({ url, options })), [], 'batch', () => false);
  expect(command.mock.calls.length).toBeGreaterThan(1);
  expect(report).toEqual({ ...makeAddReport(urls), issues: [] });
});

it('cancels the active manual format probe and closes without queueing a task', () => {
  const close = vi.fn(); command.mockImplementation(async name => name === 'probe.video' ? new Promise(() => {}) : true);
  render(<AddDialog urls={['https://example.invalid/video']} initialEntries={[]} selectItems={false} options={{ contentMode: 'manual' }} t={(_zh, en) => en} run={work => { void work(); }} close={close} added={vi.fn()} />);
  const probe = command.mock.calls.find(([name]) => name === 'probe.video');
  expect(probe?.[1].requestId).toEqual(expect.any(String));
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(close).toHaveBeenCalled(); expect(command).toHaveBeenCalledWith('probe.cancel', { id: probe?.[1].requestId });
  expect(command.mock.calls.some(([name]) => name === 'tasks.add')).toBe(false);
});

it.each(['formatId', 'format_id', 'id'])('skips an unreadable manual format and still adds the next item with its selected %s', async key => {
  const urls = ['https://example.invalid/bad', 'https://example.invalid/good']; const added = vi.fn();
  command.mockImplementation(async (name, args) => {
    if (name === 'probe.video') { if (args.url === urls[0]) throw new Error('No media'); return { title: 'Good', formats: [{ [key]: 'v', vcodec: 'h264', acodec: 'none' }] }; }
    if (name === 'tasks.add') return { ids: ['good'], results: [{ id: 'good', status: 'queued', action: 'added' }] };
    return true;
  });
  render(<AddDialog urls={urls} initialEntries={[]} selectItems={false} options={{ contentMode: 'manual' }} t={(_zh, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
  const download = await screen.findByRole('button', { name: 'Download selected items' });
  await waitFor(() => expect((download as HTMLButtonElement).disabled).toBe(false)); fireEvent.click(download);
  await waitFor(() => expect(added).toHaveBeenCalled());
  expect(added.mock.calls[0][0].issues).toEqual([{ url: urls[0], error: 'Error: No media' }]);
  expect(command).toHaveBeenCalledWith('tasks.add', { urls: [urls[1]], options: expect.objectContaining({ videoFormatId: 'v' }), report: true });
  expect(command.mock.calls.filter(([name]) => name === 'tasks.add')).toHaveLength(1);
});

it('partitions UTF-8 plans without dropping valid neighbours or sending an oversized body', async () => {
  const bytes = (args: unknown) => new TextEncoder().encode(JSON.stringify({ command: 'tasks.add', args })).length;
  const limit = 2 * 1024 * 1024;
  await fc.assert(fc.asyncProperty(fc.array(fc.constantFrom(0, 1, 700, 1100, 2200), {minLength: 1, maxLength: 6}), async sizes => {
    const plans = sizes.map((size, i) => ({ url: `https://example.test/${i}`, options: { filenameTemplate: '测'.repeat(size * 340) } }));
    const sent: number[] = [];
    command.mockImplementation(async (_name, args) => {
      sent.push(bytes(args));
      return makeAddReport(args.urls ?? args.plans.map((p: { url: string }) => p.url));
    });
    const result = await queueDownloads(plans, [], 'batch-汉字', () => false);
    expect(sent.every(n => n <= limit)).toBe(true);
    expect(result.ids).toEqual(plans.filter((_, i) => sizes[i] < 2200).map(p => p.url));
    expect(result.issues?.map(issue => issue.url)).toEqual(plans.filter((_, i) => sizes[i] >= 2200).map(p => p.url));
    command.mockClear();
  }), { seed: 68131, numRuns: 12, examples: [[[2200]], [[1, 2200, 1]], [[1100, 1100, 2200]]] });
});

it('advances past unusable manual previews and queues each selected format once in source order', async () => {
  const kind = fc.constantFrom('video', 'empty', 'missing-id', 'storyboard', 'error');
  await fc.assert(fc.asyncProperty(fc.array(kind, { minLength: 1, maxLength: 5 }), async kinds => {
    const urls = kinds.map((_, i) => `https://example.test/${i}`);
    const accepted = urls.filter((_, i) => kinds[i] === 'video');
    command.mockReset().mockImplementation(async (name, args) => {
      if (name === 'tasks.add') return makeAddReport(accepted);
      if (name !== 'probe.video') return true;
      const i = urls.indexOf(args.url);
      if (kinds[i] === 'error') throw new Error('unreadable');
      return { title: String(i), formats: kinds[i] === 'empty' ? [] : [{
        formatId: kinds[i] === 'missing-id' ? '' : `vid-${i}`, vcodec: kinds[i] === 'storyboard' ? 'none' : 'h264', acodec: 'none',
      }] };
    });
    const added = vi.fn();
    const view = render(<AddDialog urls={urls} initialEntries={[]} selectItems={false} options={{ contentMode: 'manual' }}
      t={(_, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
    try {
      await act(async () => {});
      for (const url of accepted) {
        expect((screen.getByRole('combobox') as HTMLSelectElement).value).toBe(`vid-${urls.indexOf(url)}`);
        await act(async () => fireEvent.click(screen.getByRole('button', { name: /Next media|Download selected items/ })));
      }
      expect(added).toHaveBeenCalledOnce();
      const submitted = command.mock.calls.filter(([name]) => name === 'tasks.add');
      expect(submitted).toHaveLength(Number(accepted.length > 0));
      const payload = submitted[0]?.[1];
      const plans = payload?.plans ?? (payload ? [{ url: payload.urls[0], options: payload.options }] : []);
      expect(plans.map((p: {url: string; options: DownloadOptions}) => [p.url, p.options.videoFormatId])).toEqual(accepted.map(url => [url, `vid-${urls.indexOf(url)}`]));
      expect(added.mock.calls[0][0].issues.map((i: {url: string}) => i.url)).toEqual(urls.filter(url => !accepted.includes(url)));
    } finally { view.unmount(); }
  }), { seed: 46882, numRuns: 22, examples: [[['empty', 'video']], [['video','storyboard','video']]] });
});

it('probes and adds manual formats when plain HTTP does not expose randomUUID', async () => {
  const original = Object.getOwnPropertyDescriptor(crypto, 'randomUUID');
  Object.defineProperty(crypto, 'randomUUID', { configurable: true, value: undefined });
  try {
    command.mockImplementation(async name => name === 'probe.video' ? { title: 'Video', formats: [{ formatId: 'v', vcodec: 'h264', acodec: 'none' }] } : name === 'tasks.add' ? { ids: ['video'], results: [{ id: 'video', status: 'queued', action: 'added' }] } : true);
    const added = vi.fn();
    render(<AddDialog urls={['https://example.test/video']} initialEntries={[]} selectItems={false} options={{ contentMode: 'manual' }} t={(_zh, en) => en} run={work => { void work(); }} close={vi.fn()} added={added} />);
    const download = await screen.findByRole('button', { name: 'Download selected items' });
    await waitFor(() => expect((download as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(download);
    await waitFor(() => expect(added).toHaveBeenCalledWith(expect.objectContaining({ ids: ['video'] })));
    expect(command).toHaveBeenCalledWith('probe.video', expect.objectContaining({ requestId: expect.stringMatching(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/) }));
  } finally { if (original) Object.defineProperty(crypto, 'randomUUID', original); else Reflect.deleteProperty(crypto, 'randomUUID'); }
});
