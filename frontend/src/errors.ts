import type { Translate } from './i18n';

// A missing segment can end with "write to closed file" after the 404 retries.
export const missingFragment = /fragment \d+ (?:not found|unavailable)|unable to download [^\r\n]*fragment|HTTP(?: Error)? (?:404|410)\b[^\r\n]{0,180}?\bRetrying fragment \d+\b/i;

// The desktop host can flatten verbose diagnostics into a single line.
export function diagnosticReason(message: string): string {
  return message.replace(/\[debug\][^\r\n]*/gi, line => {
    const error = line.search(/\s(?:ERROR:\s|HTTP Error [45]\d\d\b)/i);
    return error < 0 ? '' : line.slice(error);
  });
}

export function explainError(message: string, t: Translate): string {
  const delay = message.match(/HTTP Error \d{3}\. Retry after (\d{1,20}) seconds\. Verified blocks were kept/);
  if (delay) return t(`来源要求等待 ${delay[1]} 秒。已保留校验通过的分块，等待后可点“重试下载”。`, `The server requested a wait of ${delay[1]} seconds. Verified blocks are kept. Choose Retry download after the wait.`);
  const missing = message.match(/^Subtitles unavailable for (.+)\. Video download will continue without these subtitles\.$/);
  if (missing) return t(`没有 ${missing[1]} 字幕，视频将继续下载。`, `Subtitles are unavailable for ${missing[1]}. The video will continue downloading.`);
  const hints: [RegExp, string, string][] = [
    [/Download plan exceeds the 2 MiB request limit/i, '单个下载计划超过 2 MiB，请缩短链接或下载选项后重试。', 'This download plan exceeds 2 MiB. Shorten the link or its options and try again.'],
    [/Unsupported URL|This site is no longer supported/i, '当前链接或网站暂不支持下载。请确认是具体视频链接，并在“工具与更新”更新 yt-dlp 后重试；仍不支持时请换用其他来源。', 'This link or website is not currently supported. Check that it is a specific video URL and update yt-dlp under Tools & updates; use another source if it remains unsupported.'],
    [/GPU compression failed/i, 'GPU 压缩失败，任务已停止。可选择“改用 CPU 重试”；原文件保留。', 'GPU compression failed and the task stopped. Choose Retry with CPU; the source file is preserved.'],
    [/Compressed output (?:still )?exceeds the target size|Compressed output exceeds the target size|target (?:is too small|leaves too little)|Target size cannot exceed/i, '目标大小无法满足当前压缩要求。请调整目标大小后重试；原文件保留。', 'The target size cannot meet the current compression requirements. Adjust it and retry; the source is preserved.'],
    [/Source changed during compression|source changed during compression analysis|Saved source .*changed/i, '源文件在处理期间发生变化，任务已停止。请重新选择当前文件创建压缩任务。', 'The source changed during processing and the task stopped. Create a new compression task from the current file.'],
    [/Compression (?:lost|changed|reduced)|Compressed duration differs/i, '压缩结果未能完整保留原视频内容或特性，已停止保存；原文件保留。', 'The compressed result did not preserve the complete source content or features. It was not published; the source is preserved.'],
    [/No selectable video or audio formats/i, '这个链接没有可选的视频或音频格式。', 'No video or audio formats are available for this link.'],
    [/Requirements unmet: subtitles=|Requested subtitles.*unavailable/i, '来源没有所选字幕。可在“调整要求重试”中关闭字幕，或开启“无字幕时继续下载”。', 'The requested subtitles are unavailable. Disable subtitles or enable Continue when subtitles are unavailable under Adjust requirements and retry.'],
    [/Requirements unmet:/i, '来源不满足明确的画质、帧率、音轨或字幕要求，已停止此任务。选择“调整要求重试”，由你决定是否放宽。', 'The source does not meet the explicit quality, frame-rate, audio-track, or subtitle requirements. This task stopped. Choose Adjust requirements and retry to decide what to relax.'],
    [/liveFilter is set to videos/i, '当前方案仅下载非直播视频，这个来源正在直播或等待开播。请在“快速选项 → 直播筛选”选择“全部内容”，再重新添加链接。', 'This plan excludes live and upcoming streams. Under Quick options → Live stream filter, select All content and add the link again.'],
    [/liveFilter is set to live/i, '当前方案仅下载直播，这个来源是普通视频或已结束的直播回放。请将“直播筛选”改为“全部内容”，再重新添加链接。', 'This plan only includes live streams. The source is a regular video or finished recording. Select All content under Live stream filter and add the link again.'],
    [/Source duration is (?:shorter than durationMin|longer than durationMax)/i, '视频时长不符合当前方案的最小或最大时长限制。请在“快速选项 → 合集与筛选”调整时长后重新添加链接。', 'The video duration is outside this plan’s minimum or maximum. Adjust the duration under Quick options → Collections and filters and add the link again.'],
    [/Source upload date is (?:earlier than dateAfter|later than dateBefore)/i, '视频上传日期不在当前方案的日期范围内。请在“快速选项 → 合集与筛选”调整日期后重新添加链接。', 'The upload date is outside this plan’s date range. Adjust the dates under Quick options → Collections and filters and add the link again.'],
    [/^The login browser was closed, but the last Cookie sync failed:/i, '登录浏览器已关闭，但最后一次 Cookie 同步失败。此前已保存的 Cookie 会保留，请重新打开登录浏览器重试。', 'The login browser is closed, but its final cookie sync failed. Previously saved cookies are kept. Reopen the login browser to retry.'],
    [/^Could not refresh browser cookies:/i, '未能刷新浏览器 Cookie，将继续使用已保存且匹配网站的 Cookie；没有匹配记录时匿名访问。可重新打开登录浏览器重试同步。', 'Browser cookies could not be refreshed. Downloads continue with previously saved matching cookies, or anonymously when none are saved. Reopen the login browser to retry syncing.'],
    [/Session expired\. Sign in again\./i, '登录已过期，请重新登录。', 'Session expired. Sign in again.'],
    [/Service unavailable\. Check that the server is running and try again\./i, '服务暂不可用，请确认服务正在运行后重试。', 'Service unavailable. Check that the server is running and try again.'],
    [/Server returned an empty response\./i, '服务器返回了空响应，请重试。', 'Server returned an empty response. Please try again.'],
    [/Server returned an invalid response\./i, '服务器返回了无效响应，请重试。', 'Server returned an invalid response. Please try again.'],
    [/Request failed \(HTTP \d+\)\. Please try again\./i, '请求失败，请稍后重试。', 'Request failed. Please try again.'],
    [/Local file paths are available in the desktop app only\./i, '仅桌面端可以复制本地文件路径。', 'Local file paths are available in the desktop app only.'],
    [/Clipboard is unavailable\. Allow clipboard access and try again\./i, '剪贴板不可用，请允许剪贴板访问后重试。', 'Clipboard is unavailable. Allow clipboard access and try again.'],
    [/Unsupported release URL\./i, '不支持此发行版地址，请使用本项目的 GitHub 发行版页面。', 'Unsupported release URL.'],
    [/Model list authentication failed|Invalid AI API key/i, '模型列表鉴权失败，请检查 API 密钥及其权限。', 'Model list authentication failed. Check the API key and its permissions.'],
    [/does not support listing models/i, '此服务不支持获取模型列表，请手动填写模型 ID。', 'This service does not support listing models. Enter the model ID manually.'],
    [/Cannot fetch AI models|AI model service returned HTTP/i, '获取模型失败，请检查图像 API 地址和服务连接后重试。', 'Model discovery failed. Check the image API endpoint and service connection, then retry.'],
    [/No cookies to save|Open a login browser before saving/i, '请先打开登录浏览器，完成登录后 Cookie 会自动同步。', 'Open the login browser and complete sign-in. Cookies will sync automatically.'],
    [/Login window .*closed|Browser login session ended/i, '请重新打开登录浏览器以同步 Cookie；原登录状态仍按网站有效期保留。', 'Reopen the login browser to sync cookies; sign-in persists according to the site’s expiry settings.'],
    [/Install Edge, Chrome|Cannot start compatible sign-in|compatible sign-in browser startup timed out/i, '兼容登录浏览器无法启动。请确认已安装 Edge、Chrome 或 Chromium，并关闭占用应用登录配置的窗口。', 'Compatible sign-in could not start. Check that Edge, Chrome or Chromium is installed and close any window using the app’s login profile.'],
    [/Cannot query official FFmpeg release: HTTP 404/i, '所选策略没有此 FFmpeg 版本。请核对完整的官方 Release 标签，或留空选择推荐版本。', 'This FFmpeg release is unavailable for the selected policy. Check the exact official release tag, or leave it blank for the recommended release.'],
    [/This release has no matching FFmpeg build|Compatibility FFmpeg is unavailable for this platform/i, '此 FFmpeg 版本没有适合当前系统和策略的构建。请选择其他策略或官方版本。', 'This FFmpeg release has no build for the current system and policy. Choose another policy or official release.'],
    [/runtime release not found/i, '所选通道没有此版本。请核对完整的官方 Release 标签，或留空安装最新版本。', 'This release is not available in the selected channel. Check the exact official release tag, or leave it blank for the latest release.'],
    [/runtime release.*(?:HTTP (?:403|429))|(?:runtime|yt-dlp release).*github.*HTTP (?:403|429)|official FFmpeg.*HTTP (?:403|429)/i, 'GitHub 限制了组件更新请求。请稍后重试；下载网站的 Cookie 不能解决此问题。', 'GitHub has limited runtime update requests. Retry later; source-site cookies do not resolve this issue.'],
    [/Cannot query official FFmpeg release|Cannot download official FFmpeg checksums/i, '未能确认 FFmpeg 官方版本或校验信息。请检查网络和已保存的下载代理后重试。', 'The official FFmpeg release or checksums could not be confirmed. Check the network and saved download proxy, then retry.'],
    [/Cannot check latest (?:yt-dlp|runtime) release|GitHub did not resolve the latest runtime release/i, '未能确认 GitHub 最新版本。请检查网络后重试；检查失败不代表已是最新。', 'The latest GitHub version could not be confirmed. Check connectivity and retry; a failed check does not mean the installed version is current.'],
    [/runtime release lacks a trusted checksum/i, '此版本缺少可信的官方校验值，已停止安装。请选择其他官方版本。', 'Installation stopped because this release has no trusted official checksum. Choose another official release.'],
    [/incompatible with required application options/i, '此 yt-dlp 版本不支持应用所需参数，已保留原组件。请选择更新的官方版本。', 'This yt-dlp release does not support the required options. The installed component was preserved; choose a newer official release.'],
    [/checksum mismatch/i, '工具或下载包完整性校验失败，已停止执行。请重新下载组件；旧任务需要恢复其原工具版本，或重新添加链接创建新任务。', 'Integrity verification failed and execution stopped. Download the component again; existing tasks need their original tools restored, or add the link as a new task.'],
    [/Runtime download failed/i, '组件下载失败。请检查所选 GitHub / CDN 来源的网络连接，或切换下载来源后重试。', 'The component download failed. Check connectivity to the selected GitHub / CDN source, or switch download sources and retry.'],
    [/runtime.*(?:github|download failed)|connect to github/i, '组件更新连接 GitHub 失败。请检查网络和已保存的下载代理后重试。', 'The runtime update could not connect to GitHub. Check the network and saved download proxy, then retry.'],
    [/Insufficient disk space|No space left on device|disk (?:is )?full|disk quota exceeded|not enough space on the disk/i, '磁盘可用空间不足。请清理空间，或修改下载目录、处理临时目录后重试。', 'There is not enough disk space. Free space or change the download or processing folder, then retry.'],
    [/not writable|Permission denied|Access is denied|read-only file system/i, '无法写入保存目录。请检查目录权限，或选择其他目录后重试。', 'The folder is not writable. Check its permissions or choose a different folder, then retry.'],
    [/HTTP(?: Error)? 429|too many requests/i, '来源网站限制了请求。请稍后重试，或在“下载与处理”把并发分片降至 1 或 2，增大请求间隔，保存后使用当前设置重试。', 'The source site has limited requests. Retry later or open Downloads, reduce concurrent fragments to 1 or 2 and increase the request delay. Save, then retry with current settings.'],
    [/HTTP(?: Error)? 401\b/i, '来源要求登录。请确认账号有访问权限，再使用当前设置重试。', 'The source requires sign-in. Confirm access, then retry with current settings.'],
    [missingFragment, '来源缺少媒体分片，已停止保存。稍后点“重试下载”会从头下载未完成的音轨或画面，避免漏掉片段。若仍失败，请重新解析并选择其他格式。', 'A missing fragment stopped the download. Choose Retry download later to restart the unfinished track and avoid gaps. If it fails again, refresh the source and choose another format.'],
    [/HTTP(?: Error)? (?:404|410)\b/i, '链接已过期，或内容已被移除。请检查原页面，必要时重新获取链接。', 'The link may have expired or the content was removed. Check the original page and obtain a fresh link if needed.'],
    [/HTTP(?: Error)? 416\b/i, '来源不接受当前续传位置。请确认原文件是否已更换，再使用当前设置重试。', 'The server refused the resume position. Check whether the source changed, then retry with current settings.'],
    [/HTTP(?: Error)? 5\d\d\b/i, '来源服务暂时不可用。请稍后重试下载。', 'The source is temporarily unavailable. Retry the download later.'],
    [/Incomplete HTTP transfer|received fewer bytes|contenttooshorterror|incompleteread|bytes read, .* more expected/i, '连接中断，文件尚未收全。请检查网络后重试下载，已校验的分块会继续使用。', 'The transfer stopped before all bytes arrived. Check connectivity and retry to reuse verified blocks.'],
    [/Fresh cookies(?: \(not necessarily logged in\))? are needed/i, '来源网站需要较新的 Cookie，不一定需要登录。请在“网络与 Cookie”的登录浏览器中重新打开目标网页，等待 Cookie 自动同步后重新添加链接；若仍报错，可能是提取器或网站限制。', 'The source site needs fresh cookies, which do not necessarily require sign-in. Under Network, reopen the target webpage in the login browser, let cookies sync automatically, then add the link again. If it still fails, this may be an extractor or site limitation.'],
    [/confirm.*bot|sign[ -]?in|logged[ -]in|login required|authentication required/i, '来源网站要求登录或验证。请在“网络与 Cookie”打开浏览器登录，Cookie 会自动同步，再重新添加链接；已有任务保留原身份。', 'The source site requires sign-in or verification. Open browser sign-in under Network; cookies sync automatically. Add the link again; existing tasks keep their original credentials.'],
    [/HTTP(?: Error)? 403/i, '来源网站拒绝访问。请检查访问权限、Cookie 和下载代理；修改身份设置后需重新添加链接。', 'The source site refused access. Check permissions, cookies, and the download proxy; add the link again after changing credentials.'],
    [/Selected format .*no longer available|No (?:downloadable|video|audio).*format|No audio stream|Requested subtitles.*unavailable/i, '当前视频没有符合方案的格式或字幕。请重新解析，并调整画质、格式或字幕选择。', 'The video has no matching format or subtitles. Read its formats again and adjust quality, format, or subtitle choices.'],
    [/no such option|unrecognized (?:option|argument)/i, '当前工具不支持应用所需参数。请更新运行时组件后重新添加链接；Docker 需更新镜像。', 'The tool does not support the required options. Update runtime components and add the link again; Docker installations require an updated image.'],
    [/is not installed|Cannot start (?:yt-dlp|ffmpeg|ffprobe|deno|qjs)/i, '运行时组件缺失或无法启动。请在“工具与更新”检查或重新安装组件；Docker 需检查镜像内组件。', 'A runtime component is missing or cannot start. Check or reinstall it under Tools & updates; Docker installations must check the image components.'],
    [/timed? ?out|timeout|connection refused|connection reset|unable to download webpage|SSL|TLS|unexpected EOF|EOF occurred/i, '连接来源网站失败。请检查网络和下载代理后重试。', 'Connection to the source site failed. Check the network and download proxy, then retry.'],
    [/local file is missing|result file.*(?:missing|not found)/i, '结果文件不存在。请确认文件未被移动或删除，再重试读取。', 'The result file is missing. Check whether it was moved or deleted, then retry reading it.'],
    [/Unable to save preference/i, '未能保存选项，已保留原设置。请稍后重试。', 'The preference could not be saved. The previous setting was kept. Please retry.'],
    [/Destination changed|Another active task uses this filename|Confirm replacing these existing files/i, '保存位置已有文件或正在被其他任务使用。请重新确认同名文件的处理方式，或改名保存。', 'The destination has changed or is used by another task. Confirm how to handle existing files again, or save with a different name.'],
    [/Cannot read the clipboard\. Paste the links manually\./i, '无法读取剪贴板，请手动粘贴链接。', 'Cannot read the clipboard. Paste the links manually.'],
    [/Cookie file must be at most 2 MiB/i, 'Cookie 文件不能超过 2 MiB。', 'Cookie file must be at most 2 MiB.'],
    [/Image must be at most 25 MiB/i, '图片不能超过 25 MiB。', 'Image must be at most 25 MiB.'],
    [/Add at most 1000 URLs at once/i, '一次最多添加 1000 个链接。', 'Add at most 1000 URLs at once.'],
    [/No HTTP \/ HTTPS download links found|Invalid URL|Only HTTP and HTTPS media URLs|Enter (?:a public |an? )?HTTP \/ HTTPS|URL cannot include login credentials/i, '请输入有效的 HTTP / HTTPS 链接，且不要包含登录凭据。', 'Enter valid HTTP / HTTPS URLs without login credentials.'],
    [/Section end must follow start/i, '片段结束时间必须晚于开始时间。', 'The section end must follow its start.'],
    [/Duration range is reversed|Invalid duration filter|Invalid timestamp/i, '请输入有效的时长或时间范围，结束时间不能早于开始时间。', 'Enter a valid duration or time range; its end must not precede its start.'],
    [/Invalid date:/i, '请输入有效日期，例如 2026-10-18。', 'Enter a valid date, for example 2026-10-18.'],
    [/Completion date format must/i, '完成时间格式须为 1–80 个字节的文本，且不能包含换行等控制字符。', 'The completion time format must be 1–80 bytes without control characters.'],
    [/Filename template (?:must be a filename|supports title)|Invalid output filename/i, '请输入有效文件名，不要包含目录或不支持的占位符。', 'Enter a valid filename without directories or unsupported placeholders.'],
    [/Select subtitle languages before embedding subtitles/i, '嵌入字幕前，请先选择字幕语言。', 'Select subtitle languages before embedding subtitles.'],
    [/Invalid rate limit|Unsupported proxy scheme/i, '网络设置无效。请检查速度限制或代理地址后重试。', 'The network settings are invalid. Check the speed limit or proxy URL, then retry.'],
    [/^Invalid \w+:|^Invalid (?:live wait interval|playlist items|format ID|subtitle language|SponsorBlock category)$|^Manual mode requires|^Select at least one SponsorBlock category|^(?:Cover frames|Fragment concurrency|JPEG quality|Request delay) must be|^firstN is too large/i, '下载设置无效，请检查所选选项和输入范围后重试。', 'The download settings are invalid. Check the selected options and input ranges, then retry.'],
  ];
  const reason = diagnosticReason(message);
  const hint = hints.find(([pattern]) => pattern.test(reason));
  if (hint) return t(hint[1], hint[2]);
  const summary = message.split(/\r?\n|详细错误[：:]|Details:/i)[0].trim();
  if (summary.length <= 240 && /[\u4e00-\u9fff]/.test(summary) && !/\\|https?:\/\/|\[debug\]|Traceback|Exception|exited with code|failed to|error:/i.test(summary)) return summary;
  return t('操作未完成，请查看日志了解详情。', 'The operation could not be completed. View the logs for details.');
}
