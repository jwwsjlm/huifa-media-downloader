import { diagnosticReason, explainError } from './errors';
import type { Translate } from './i18n';
import type { Task } from './types';

type Help = { title: string; message: string; action: string; label?: string };
type Stopped = Pick<Task, 'status' | 'error' | 'kind' | 'conversion' | 'compression' | 'live' | 'destinationConflict'>;

export function recoveryFor(task: Stopped, t: Translate): Help | undefined {
  if (task.status !== 'failed' && task.status !== 'processing_failed') return;
  const raw = diagnosticReason(task.error || '');
  const hint = () => explainError(raw, t);
  const media = task.kind !== 'assets' && !task.conversion;
  const result = (title: string, action: string, message: string, label?: string) => ({ title, action, message, label });
  if (task.destinationConflict) return result(t('文件同名', 'Filename conflict'), 'destination',
    t('选择改名或明确要替换的文件，确认后再继续保存。', 'Rename the result or choose which files to replace before saving.'));
  if (/insufficient disk space|no space left|disk (?:is )?full|disk quota|not enough space on the disk|not writable|permission denied|access is denied|read-only file system/i.test(raw))
    return result(t('存储空间或权限不足', 'Storage unavailable'), 'downloads',
      t('先清理空间，确认原目录可写，再返回任务重试。更改下载目录只影响新任务。', 'Free space and check that the original folder is writable. Then return here and retry. A folder change applies to new tasks.'),
      t('检查存储空间', 'Check storage'));
  if (/frozen \S+ runtime|runtime (?:is missing|checksum)|no such option|unrecognized (option|argument)|is not installed|cannot start (yt-dlp|ffmpeg|ffprobe)|unsupported url/i.test(raw))
    return result(t('检查下载组件', 'Check the downloader'), 'tools',
      media ? t('检查并更新对应组件。要在此任务使用新版本，请返回后选择“使用当前设置重试”。', 'Check the required tool. To use its new version, return here and choose Retry with current settings.') : hint(),
      t('打开工具与更新', 'Open tools'));
  if (task.status === 'processing_failed') {
    if (/source .*changed|source .*missing|saved downloaded media changed|original file .*missing/i.test(raw))
      return result(t('源文件已变化', 'Source file changed'), media ? 'retryCurrent' : 'logs',
        media ? t('本地来源无法通过校验。请重新解析并下载，原有结果文件保留。', 'The local source could not be verified. Fetch it again. Existing results are kept.')
          : t('请确认源文件仍在原位置，必要时重新选择文件。日志会显示失败步骤。', 'Check that the source is still in its original location. The log identifies the failed step.'));
    if (task.compression?.encoder && task.compression.encoder !== 'libx265' && /gpu|nvenc|qsv|amf|encoder/i.test(raw))
      return result(t('硬件编码失败', 'Hardware encoding failed'), 'compressRetryCpu',
        t('可改用 CPU 处理同一份源文件，速度可能稍慢。', 'Use the CPU to process the same source. This may take longer.'));
    return result(t('媒体处理未完成', 'Processing stopped'), 'retry',
      t('先重试处理。会先校验已有源文件，再继续合并、转换或保存，无需重新下载。', 'Retry processing. The app verifies the saved sources and continues processing or saving without downloading again.'));
  }
  if (media && raw.includes('Requirements unmet:')) return result(t('所选格式不可用', 'Format unavailable'), 'configure', hint());
  if (!media && raw.includes('Requirements unmet:')) return result(t('来源不满足要求', 'Source requirements not met'), 'logs',
    t('请查看日志确认缺少的素材，再调整原任务的要求。', 'Check the log for missing sources and revise the original task.'));
  if (/HTTP(?: Error)? 429\b|too many requests/i.test(raw)) return result(t('来源限流', 'Too many requests'), 'downloads',
    media || /Retry after \d+ seconds/i.test(raw) ? hint()
      : t('来源网站限制了请求。请稍后再点“重试下载”。', 'The site has limited requests. Wait before choosing Retry download.'),
    t('调整下载设置', 'Adjust download settings'));
  if (/HTTP(?: Error)? (?:401|403)\b|sign[ -]?in|confirm.*bot|login required|logged[ -]in|authentication required|fresh cookies/i.test(raw))
    return result(t('来源拒绝访问', 'Access denied'), 'network',
      media ? t('请先确认你有访问权限。在网络设置中检查浏览器登录状态，保存后返回，选择“使用当前设置重试”。', 'Open browser sign-in under Network and confirm access. Save any changes, then return here and choose Retry with current settings.') : hint(),
      t('打开网络设置', 'Open network settings'));
  if (/HTTP(?: Error)? 416\b|selected format .*no longer available/i.test(raw) && media)
    return result(t('需要重新解析', 'Refresh the source'), 'retryCurrent', hint());
  if (/fragment \d+ (?:not found|unavailable)|unable to download .*fragment/i.test(raw))
    return result(t('缺少媒体分片', 'Missing media fragment'), 'retry',
      t('来源缺少部分片段，已停止保存。稍后重试下载，仍然失败时可重新解析并选择其他格式。', 'A missing fragment stopped the download. Retry later or refresh the source and choose another format.'));
  if (/HTTP(?: Error)? (?:404|410)\b/i.test(raw)) return result(t('链接已失效', 'Link unavailable'), 'newLink', hint(), t('输入新链接', 'Enter a new link'));
  if (/HTTP(?: Error)? 5\d\d\b/i.test(raw))
    return result(t('来源暂不可用', 'Source temporarily unavailable'), 'retry', hint());
  if (/timed? ?out|timeout|network|connection|unexpected eof|incomplete|broken pipe|bytes read|remote end closed|unable to download webpage|name resolution|getaddrinfo/i.test(raw))
    return result(t('连接中断', 'Connection interrupted'), 'retry',
      task.live ? t('请检查网络后重新连接直播。中断期间的内容可能无法补回。', 'Reconnect to the live stream once the network is stable. Missed footage may be unavailable.')
        : /Retry limit reached\. Verified blocks were kept/.test(raw)
        ? t('已自动重试 2 次，进度已保存。网络恢复后点“重试下载”，会先校验缓存再继续。', 'Both automatic retries failed. Your progress is saved. Retry when online to verify the cache and continue.')
        : t('网络恢复后点击重试下载。可用的缓存会继续使用，来源不支持续传时会从头下载。', 'Retry when the network is stable. The app will try to resume. If the site cannot resume, the transfer starts over.'));
  return result(t('下载未完成', 'Download stopped'), raw ? 'logs' : 'retry',
    raw ? hint() : t('可以先按原设置重试。若仍失败，请查看日志中最后一条错误。', 'Retry with the saved plan. If it fails again, check the last error in the log.'));
}

// Before admission there is no task, log or partial file to return to.
export function linkAdvice(error: string, t: Translate) {
  const help = recoveryFor({ status: 'failed', error }, t);
  switch (help?.action) {
    case 'tools': return { ...help, message: t('检查下载组件和链接是否受支持，更新后回到下载任务重新添加。', 'Check tool updates and site support. Return to Downloads to add this link again.') };
    case 'network': return { ...help, message: t('请先确认你有访问权限。在网络设置中检查登录状态和代理，再回到下载任务添加链接。', 'Confirm access, check browser sign-in and proxy settings, then add the link again in Downloads.') };
    case 'downloads': return { ...help, message: /429|too many requests/i.test(error)
      ? t('来源限制了请求。请等待一段时间，必要时减少并发分片或增大请求间隔，再重新添加。', 'The site is limiting requests. Wait, reduce concurrency or increase the request delay, then add the link again.')
      : t('请检查可用空间和下载目录的写入权限，解决后再添加。', 'Check the available space and folder permissions before adding this link again.') };
    case 'newLink': return { ...help, label: t('检查链接', 'Check the link') };
    default: return { action: 'retry', label: t('重试此链接', 'Retry this link'),
      message: t('未能读取这个链接。请确认视频页面可以打开，网络恢复后可以重试。', 'Could not read this link. Check that the video page opens, then retry when online.') };
  }
}
