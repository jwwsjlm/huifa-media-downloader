import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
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

it('skips an unreadable manual format and still adds the next item with its selected format', async () => {
  const urls = ['https://example.invalid/bad', 'https://example.invalid/good']; const added = vi.fn();
  command.mockImplementation(async (name, args) => {
    if (name === 'probe.video') { if (args.url === urls[0]) throw new Error('No media'); return { title: 'Good', formats: [{ formatId: 'v', vcodec: 'h264', acodec: 'none' }] }; }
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
