import { useEffect, useMemo, useRef, useState } from 'react';
import { Button, Check, Empty, Field, Modal } from './components';
import { host } from './transport';
import { VirtualList } from './VirtualList';
import { bytes, duration } from './task';
import { commandOptions } from './options';
import { newRequestId } from './requestId';
import type { AddReport, CollectionEntry, DownloadOptions, Format, VideoProbe } from './types';
import type { Translate } from './i18n';
import type { Run } from './App';

interface Planned { url: string; options: DownloadOptions }
const selectable = (entry: CollectionEntry) => entry.available !== false && !entry.error;
export async function queueDownloads(plans: Planned[], issues: NonNullable<AddReport['issues']>, requestId: string, isCancelled: () => boolean): Promise<AddReport> {
  const report: AddReport = { ids: [], results: [], issues };
  const encoder = new TextEncoder();
  const bytes = (value: unknown) => encoder.encode(JSON.stringify(value)).length;
  const body = (args: unknown) => bytes({ command: 'tasks.add', args });
  const limit = 2 * 1024 * 1024;
  // Empty array already includes the brackets. Charge one comma except for the first item.
  const budget = limit - body({ plans: [], requestId }) + 1;
  for (let start = 0; start < plans.length && !isCancelled();) {
    const entries: Planned[] = [];
    let remaining = budget;
    while (start < plans.length && entries.length < 1000) {
      const plan = plans[start];
      const entry = { url: plan.url, options: commandOptions(plan.options) };
      const size = bytes(entry) + 1;
      if (plans.length > 1 && size > remaining) break;
      entries.push(entry);
      remaining -= size;
      start++;
    }
    if (!entries.length) {
      issues.push({ url: plans[start++].url, error: 'Download plan exceeds the 2 MiB request limit' });
      continue;
    }
    const args = plans.length === 1 ? { urls: [entries[0].url], options: entries[0].options, report: true } : { plans: entries, requestId };
    if (plans.length === 1 && body(args) > limit) {
      issues.push({ url: entries[0].url, error: 'Download plan exceeds the 2 MiB request limit' });
      continue;
    }
    try {
      const value = await host.command<AddReport>('tasks.add', args);
      if (value?.results) { report.ids.push(...value.ids); report.results.push(...value.results); }
      if (value?.issues) issues.push(...value.issues);
      if (value?.cancelled) { report.cancelled = true; break; }
    } catch (reason) {
      issues.push(...entries.map(plan => ({ url: plan.url, error: String(reason) })));
    }
  }
  return report;
}

export function AddDialog({ urls, options, close, added, run, t, initialEntries, selectItems }: { urls: string[]; options: DownloadOptions; close: () => void; added: (report: AddReport) => void; run: Run; t: Translate; initialEntries: CollectionEntry[]; selectItems: boolean }) {
  const entries = initialEntries;
  const choices = useMemo(() => entries.filter(selectable).map(entry => entry.url), [entries]);
  const [busy, setBusy] = useState(!selectItems); const [adding, setAdding] = useState(false);
  const [selected, setSelected] = useState(() => new Set(choices));
  const [search, setSearch] = useState(''); const [filter, setFilter] = useState('all'); const [sort, setSort] = useState('source'); const [active, setActive] = useState('');
  const [plans, setPlans] = useState(() => selectItems ? [] : urls);
  const accepted = useRef<Planned[]>([]);
  const single = useMemo(() => ({ ...options, collectionMode: 'single' }), [options]);
  const [index, setIndex] = useState(selectItems ? -1 : 0); const [probe, setProbe] = useState<VideoProbe | null>(null);
  const [video, setVideo] = useState(''); const [audio, setAudio] = useState<Set<string>>(new Set()); const [contentMode, setContentMode] = useState(options.contentMode === 'audio' ? 'audio' : 'video');
  const requestId = useRef(''); const pendingBatch = useRef(false); const cancelled = useRef(false); const issues = useRef<NonNullable<AddReport['issues']>>([]);
  const cancel = () => { cancelled.current = true; if (requestId.current) void host.command('probe.cancel', { id: requestId.current, ...(pendingBatch.current ? { pendingBatch: true } : {}) }).catch(() => {}); if (!adding) close(); };
  useEffect(() => {
    if (index < 0 || index >= plans.length) return;
    let disposed = false; const id = newRequestId(); requestId.current = id; setBusy(true); setProbe(null);
    void host.command<VideoProbe>('probe.video', { url: plans[index], options: commandOptions(single), requestId: id }).then(result => {
      if (disposed || cancelled.current) return;
      const first = result.formats.find(isVideo);
      const hasAudio = result.formats.some(isAudio);
      if (!first && !hasAudio) throw new Error('No selectable video or audio formats');
      setProbe(result);
      setVideo(first ? formatId(first) : '');
      setContentMode(mode => !first ? 'audio' : hasAudio ? mode : 'video');
      setAudio(new Set()); setBusy(false);
    }).catch(reason => {
      if (disposed || cancelled.current) return;
      issues.current.push({ url: plans[index], error: String(reason) });
      advance();
    });
    return () => { disposed = true; void host.command('probe.cancel', { id }).catch(() => {}); };
  }, [index, plans, single]);
  const entryMap = useMemo(() => Object.fromEntries(entries.map(entry => [entry.url, entry])), [entries]);
  const editingFormat = index >= 0;
  const sorted = useMemo(() => {
    if (editingFormat) return [];
    const query = search.toLowerCase();
    const rows = entries.filter(entry => !query || `${entry.title} ${entry.url}`.toLowerCase().includes(query));
    if (sort === 'title') rows.sort((a, b) => (a.title || a.url).localeCompare(b.title || b.url));
    if (sort === 'duration') rows.sort((a, b) => (b.duration || 0) - (a.duration || 0));
    return rows.map(entry => entry.url);
  }, [entries, search, sort, editingFormat]);
  const ids = filter === 'selected' ? sorted.filter(id => selected.has(id)) : sorted;
  const commit = (values: Planned[]) => {
    requestId.current = newRequestId();
    pendingBatch.current = values.length > 1;
    setBusy(true); setAdding(true);
    run(async () => {
      const failures = [...initialEntries.filter(entry => entry.error).map(entry => ({ url: entry.url, error: entry.error! })), ...issues.current];
      try {
        const report = await queueDownloads(values, failures, requestId.current, () => cancelled.current);
        added({ ...report, cancelled: cancelled.current || report.cancelled });
      }
      finally { setBusy(false); setAdding(false); }
    });
  };
  const confirmSelection = () => {
    const chosen = choices.filter(url => selected.has(url));
    if (options.contentMode !== 'manual') { commit(chosen.map(url => ({ url, options: single }))); return; }
    setPlans(chosen); setIndex(0);
  };
  const advance = () => {
    if (index + 1 < plans.length) setIndex(index + 1);
    else commit(accepted.current);
  };
  const nextFormat = () => {
    if (!probe) return;
    const formatId = contentMode === 'video' ? video : '';
    accepted.current.push({ url: plans[index], options: { ...single, contentMode, formatId, videoFormatId: formatId, audioFormatIds: [...audio] } });
    advance();
  };
  const toggle = (id: string, checked: boolean) => setSelected(current => { const value = new Set(current); checked ? value.add(id) : value.delete(id); return value; });
  const row = (id: string) => { const entry = entryMap[id]; return <div className="collection-row-content"><Check label={t(`选择 ${entry.title}`, `Select ${entry.title}`)} className="collection-check" checked={selected.has(id)} disabled={entry.available === false || Boolean(entry.error)} onChange={event => toggle(id, event.target.checked)} /><div className="row-main"><strong className="truncate">{entry.title || entry.url}</strong><small className={`truncate ${entry.error ? 'error-text' : ''}`}>{entry.error || entry.url}</small></div><small>{duration(entry.duration)}</small></div>; };
  const formats = probe?.formats || []; const videoFormats = formats.filter(isVideo); const audioFormats = formats.filter(isAudio);
  return <Modal title={index >= 0 ? t('选择下载格式', 'Choose download format') : t('选择下载项目', 'Choose download items')} subtitle={index >= 0 ? `${index + 1} / ${plans.length} · ${probe?.title || plans[index]}` : t(`共 ${entries.length} 项，已选 ${selected.size} 项`, `${entries.length} items, ${selected.size} selected`)} close={cancel} wide t={t} footer={<><Button onClick={cancel}>{t('取消', 'Cancel')}</Button><Button tone="primary" icon="download" disabled={busy || index < 0 && !selected.size || index >= 0 && (!probe || contentMode === 'video' && !video || contentMode === 'audio' && !audio.size)} onClick={index >= 0 ? nextFormat : confirmSelection}>{busy ? adding ? t('加入队列中…', 'Adding to queue…') : t('解析中…', 'Parsing…') : index >= 0 && index + 1 < plans.length ? t('下一个媒体', 'Next media') : t('下载已选项目', 'Download selected items')}</Button></>}>
    {busy ? <Empty title={adding ? t('正在加入下载队列…', 'Adding downloads to the queue…') : t('正在解析媒体…', 'Reading media…')} /> : index >= 0 ? <><div className="toolbar"><button type="button" className={contentMode === 'video' ? 'filter-tab active' : 'filter-tab'} aria-pressed={contentMode === 'video'} disabled={!videoFormats.length} onClick={() => setContentMode('video')}>{t('视频', 'Video')}</button><button type="button" className={contentMode === 'audio' ? 'filter-tab active' : 'filter-tab'} aria-pressed={contentMode === 'audio'} disabled={!audioFormats.length} onClick={() => setContentMode('audio')}>{t('音频', 'Audio')}</button><span className="muted">{t('选择精确来源格式；音轨可多选。', 'Choose exact source formats; select multiple audio tracks.')}</span></div>{contentMode === 'video' && <Field label={t('视频格式', 'Video format')}><select value={video} onChange={event => setVideo(event.target.value)}>{videoFormats.map(format => <option value={formatId(format)} key={formatId(format)}>{formatLabel(format)}</option>)}</select></Field>}<section className="format-audio"><h3>{t('音轨', 'Audio tracks')}</h3>{contentMode === 'video' && <p className="muted">{t('不选择时自动使用最佳匹配音轨。', 'Leave empty to use the best matching audio track.')}</p>}{audioFormats.map(format => <Check key={formatId(format)} label={formatLabel(format)} checked={audio.has(formatId(format))} onChange={event => setAudio(current => { const next = new Set(current); event.target.checked ? next.add(formatId(format)) : next.delete(formatId(format)); return next; })} />)}</section></> : <><div className="toolbar"><input type="search" aria-label={t('搜索合集', 'Search collection')} placeholder={t('搜索标题、链接', 'Search title and URL')} value={search} onChange={event => setSearch(event.target.value)} /><select aria-label={t('筛选项目', 'Filter items')} value={filter} onChange={event => setFilter(event.target.value)}><option value="all">{t('全部项目', 'All items')}</option><option value="selected">{t('已选择', 'Selected')}</option></select><select aria-label={t('合集排序', 'Collection sort')} value={sort} onChange={event => setSort(event.target.value)}><option value="source">{t('来源顺序', 'Source order')}</option><option value="title">{t('标题', 'Title')}</option><option value="duration">{t('时长', 'Duration')}</option></select></div><div className="actions collection-selection"><Button icon="check" onClick={() => setSelected(new Set(choices))}>{t('全选', 'Select all')}</Button><Button icon="close" onClick={() => setSelected(new Set())}>{t('全不选', 'Select none')}</Button><span className="muted">{t('筛选不会改变已选项目。', 'Filtering keeps selected items.')}</span></div><div className="modal-list-holder">{ids.length ? <VirtualList ids={ids} selected={active} onSelect={setActive} renderRow={row} label={t('合集项目列表', 'Collection item list')} scrollKey="collection" /> : <Empty title={t('没有匹配的项目', 'No matching items')} />}</div></>}
  </Modal>;
}
function formatId(format: Format): string { return String(format.formatId || format.id || format.format_id || ''); }
const isVideo = (format: Format) => Boolean(formatId(format) && format.vcodec && format.vcodec !== 'none');
const isAudio = (format: Format) => Boolean(formatId(format) && !isVideo(format) && format.acodec && format.acodec !== 'none');
function formatLabel(format: Format): string { return [formatId(format), format.height ? `${format.height}p` : '', format.ext, format.vcodec !== 'none' ? format.vcodec : format.acodec, format.fps ? `${format.fps} fps` : '', format.language, format.abr ? `${Math.round(format.abr)} kbps` : '', format.filesize ? bytes(format.filesize) : '', format.formatNote || format.format_note].filter(Boolean).join(' · '); }
