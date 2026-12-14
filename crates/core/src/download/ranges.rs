//! Bounded transfers of plain HTTP media. An unsupported response falls back
//! to the existing downloader. A partial file is never handed to that downloader.
use super::{App, LineCallback, Task, byte_count, text};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use reqwest::{Client, Response, Url, header::*};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, task::spawn_blocking};
use tokio_util::sync::CancellationToken;

const MIB: u64 = 1024 * 1024;
const MAX_BLOCKS: u64 = 65536;

// Fewer requests for long videos. At most one bounded buffer per lane.
fn block_size(size: u64) -> u64 {
    match size / MIB {
        0..128 => 2 * MIB,
        128..1024 => 4 * MIB,
        _ => 8 * MIB,
    }
}

pub(super) struct Direct<'a> {
    pub app: &'a App,
    pub task: &'a Task,
    pub directory: &'a Path,
    pub index: usize,
    pub lanes: u32,
    pub cancel: &'a CancellationToken,
    pub progress: &'a LineCallback,
}

struct Source {
    client: Client,
    url: Url,
}

struct Pending {
    index: u64,
    saved: u32,
    data: Vec<u8>,
}

enum Issue {
    Unsupported,
    Retry(u16, Option<u64>),
}

fn retry_after(value: &str) -> Option<u64> {
    value.trim().parse().ok().or_else(|| {
        let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        Some((date.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
    })
}

fn strong_tag(headers: &HeaderMap) -> Option<&HeaderValue> {
    let mut tags = headers.get_all(ETAG).iter();
    let tag = tags.next()?;
    if tags.next().is_some() {
        return None;
    }
    let inner = tag.as_bytes().strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    (!inner.is_empty() && inner.iter().all(|b| *b >= 0x21 && *b != b'"' && *b != 0x7f))
        .then_some(tag)
}

fn range_length(headers: &HeaderMap, range: &str) -> Option<u64> {
    let mut values = headers.get_all(CONTENT_RANGE).iter();
    let (interval, length) = values
        .next()?
        .to_str()
        .ok()?
        .strip_prefix("bytes ")?
        .split_once('/')?;
    if values.next().is_some() || interval != range || !length.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    length.parse().ok()
}

fn supported_size(size: u64) -> bool {
    size >= 8 * MIB && size.div_ceil(block_size(size)) <= MAX_BLOCKS
}

fn source_headers(info: &Value, format: &Value) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    for source in [info, format] {
        if [
            "fragments",
            "manifest_url",
            "cookies",
            "player_url",
            "extra_param_to_segment_url",
            "extra_param_to_key_url",
            "hls_aes",
            "impersonate",
            "request_data",
        ]
        .iter()
        .any(|key| !source[*key].is_null())
            || !matches!(source["has_drm"], Value::Null | Value::Bool(false))
            || !source["downloader_options"].is_null()
                && source["downloader_options"]
                    .as_object()
                    .is_none_or(|o| !o.is_empty())
        {
            return None;
        }
        if source["http_headers"].is_null() {
            continue;
        }
        for (raw, value) in source["http_headers"].as_object()? {
            let name = HeaderName::from_bytes(raw.as_bytes()).ok()?;
            match name.as_str() {
                "user-agent" | "accept" | "accept-language" | "referer" | "origin"
                | "sec-fetch-mode" | "sec-fetch-site" | "sec-fetch-dest" => {
                    headers.insert(name, HeaderValue::from_str(value.as_str()?).ok()?);
                }
                "accept-encoding" => {}
                _ => return None,
            }
        }
    }
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    Some(headers)
}

impl Source {
    async fn get(
        &self,
        start: u64,
        end: u64,
        expected: Option<u64>,
        tag: Option<&HeaderValue>,
    ) -> Result<(Response, u64), Issue> {
        let range = format!("{start}-{}", end - 1);
        let mut req = self
            .client
            .get(self.url.clone())
            .header(RANGE, format!("bytes={range}"));
        if let Some(tag) = tag {
            req = req.header(IF_RANGE, tag);
        }
        let res = req.send().await.map_err(|_| Issue::Retry(0, None))?;
        let headers = res.headers();
        let code = res.status().as_u16();
        if matches!(code, 408 | 429 | 500 | 502 | 503 | 504) {
            return Err(Issue::Retry(
                code,
                headers
                    .get(RETRY_AFTER)
                    .and_then(|h| retry_after(h.to_str().ok()?)),
            ));
        }
        if headers
            .get(CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
            || headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_none_or(|v| {
                    let mime = v
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    !(mime.starts_with("video/")
                        || mime.starts_with("audio/")
                        || mime == "application/octet-stream")
                })
        {
            return Err(Issue::Unsupported);
        }
        let size = match code {
            200 if tag.is_none() && !headers.contains_key(CONTENT_RANGE) => res.content_length(),
            206 if strong_tag(headers).is_some_and(|value| tag.is_none_or(|old| old == value))
                && res.content_length() == Some(end - start) =>
            {
                range_length(headers, &range)
            }
            _ => None,
        }
        .ok_or(Issue::Unsupported)?;
        // With a complete 200 response the server is already sending the file.
        // Avoid another download for a small direct link of initially unknown size.
        if end > size
            || expected.is_some_and(|expected| size != expected)
            || !(supported_size(size) || code == 200 && size < 8 * MIB)
        {
            return Err(Issue::Unsupported);
        }
        Ok((res, size))
    }

    async fn piece(
        &self,
        pending: &mut Pending,
        total: u64,
        tag: &HeaderValue,
        received: &AtomicU64,
    ) -> Result<(u64, Vec<u8>), Issue> {
        let block = block_size(total);
        let base = pending.index * block;
        let start = base + u64::from(pending.saved);
        let end = (base + block).min(total);
        let size = (end - start) as usize;
        let (mut response, _) = self.get(start, end, Some(total), Some(tag)).await?;
        // The caller owns this buffer even when a sibling request fails.
        let data = &mut pending.data;
        data.reserve_exact(size);
        while let Some(chunk) = response.chunk().await.map_err(|_| Issue::Retry(0, None))? {
            if data.len() + chunk.len() > size {
                return Err(Issue::Unsupported);
            }
            data.extend_from_slice(&chunk);
            received.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        if data.len() != size {
            return Err(Issue::Retry(0, None));
        }
        Ok((pending.index, std::mem::take(data)))
    }
}

// The map contains one SHA-256 per block, optionally followed by a table of
// saved prefix lengths. A zero length with a digest means a whole block.
// Re-read every marked interval, including short prefixes, before trusting it.
struct Partial {
    media: File,
    marks: File,
    saved: Vec<u32>,
    has_lengths: bool,
    bytes: u64,
}

impl Partial {
    fn open(path: &Path, size: u64, cancel: &CancellationToken) -> Result<Self> {
        let open = |p: &Path| -> Result<File> {
            crate::reject_links(p)?;
            Ok(File::options()
                .read(true)
                .write(true)
                .truncate(false)
                .create(true)
                .open(p)?)
        };
        let mut media = open(path)?;
        let mut marks = open(&path.with_extension("map"))?;
        let block = block_size(size);
        let count = size.div_ceil(block) as usize;
        let file_size = media.metadata()?.len();
        let mark_size = marks.metadata()?.len();
        ensure!(
            file_size <= size && mark_size <= (count * 36) as u64,
            "Unexpected size of partial HTTP media"
        );
        let mut saved = vec![0u32; count];
        let mut table = vec![0; count * 36];
        marks.read_exact(&mut table[..mark_size as usize])?;
        let (digests, lengths) = table.split_at(count * 32);
        let mut bytes = 0;
        let mut buf = vec![0; block as usize];
        let digests = digests.as_chunks::<32>().0;
        let lengths = lengths.as_chunks::<4>().0;
        for (index, (digest, prefix)) in digests.iter().zip(lengths).enumerate() {
            ensure!(!cancel.is_cancelled(), "Operation interrupted");
            let start = index as u64 * block;
            let max = block.min(size - start);
            let prefix = u32::from_le_bytes(*prefix);
            let len = if prefix == 0 { max } else { u64::from(prefix) };
            if *digest == [0; 32] || len > max || file_size < start + len {
                continue;
            }
            media.seek(SeekFrom::Start(start))?;
            let block = &mut buf[..len as usize];
            media.read_exact(block)?;
            if Sha256::digest(block).as_slice() == digest {
                saved[index] = len as u32;
                bytes += len;
            }
        }
        Ok(Self {
            media,
            marks,
            saved,
            has_lengths: mark_size > (count * 32) as u64,
            bytes,
        })
    }
    fn write(mut self, index: u64, data: Vec<u8>, size: u64) -> Result<Self> {
        let block = block_size(size);
        let start = index * block;
        let previous = self.saved[index as usize] as usize;
        let length = previous + data.len();
        let limit = block.min(size - start) as usize;
        ensure!(length <= limit, "Unexpected HTTP block size");
        self.media.seek(SeekFrom::Start(start))?;
        let mut hash = Sha256::new();
        if previous > 0 {
            let mut prefix = vec![0; previous];
            self.media.read_exact(&mut prefix)?;
            hash.update(prefix);
            self.marks.seek(SeekFrom::Start(index * 32))?;
            let mut digest = [0; 32];
            self.marks.read_exact(&mut digest)?;
            ensure!(
                hash.clone().finalize().as_slice() == digest,
                "Saved HTTP block changed during download"
            );
        }
        self.media.write_all(&data)?;
        self.marks.seek(SeekFrom::Start(index * 32))?;
        self.marks.write_all(&hash.chain_update(&data).finalize())?;
        if length < limit || self.has_lengths {
            self.has_lengths = true;
            let offset = self.saved.len() as u64 * 32 + index * 4;
            self.marks.seek(SeekFrom::Start(offset))?;
            let prefix = if length == limit { 0 } else { length as u32 };
            self.marks.write_all(&prefix.to_le_bytes())?;
        }
        self.saved[index as usize] = length as u32;
        self.bytes += data.len() as u64;
        if self.bytes == size {
            self.media.sync_all()?;
            self.marks.sync_all()?;
            ensure!(
                self.media.metadata()?.len() == size,
                "Incomplete HTTP media"
            );
        }
        Ok(self)
    }

    fn checkpoint(mut self, pending: Vec<Pending>, size: u64) -> Result<Self> {
        for piece in pending {
            if !piece.data.is_empty() {
                self = self.write(piece.index, piece.data, size)?;
            }
        }
        self.media.sync_data()?;
        self.marks.sync_data()?;
        Ok(self)
    }
}

impl Direct<'_> {
    pub(super) async fn download(&self, info: &Value, format: &Value) -> Result<Option<PathBuf>> {
        // yt-dlp's Generic extractor usually omits filesize even for a plain MP4.
        // Never use an estimate for byte offsets or infer a size from a playlist.
        let expected = byte_count(&format["filesize"]).filter(|n| *n != 0);
        let direct_link = info["direct"] == true
            && text(info, "extractor_key") == "Generic"
            && text(format, "url") == self.task.url;
        let ext = text(format, "ext");
        if self.lanes < 2
            || !expected.map_or(direct_link, supported_size)
            || !matches!(
                ext,
                "mp4" | "m4a" | "mkv" | "webm" | "mov" | "mp3" | "opus" | "ogg" | "flac" | "aac"
            )
            || !matches!(text(format, "protocol"), "http" | "https")
        {
            return Ok(None);
        }
        let Ok(url) = Url::parse(text(format, "url")) else {
            return Ok(None);
        };
        if url.scheme() != text(format, "protocol")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Ok(None);
        }
        let Some(headers) = source_headers(info, format) else {
            return Ok(None);
        };
        let base = format!("source-{}.{ext}", self.index);
        let output = self.directory.join(&base);
        if output.try_exists()? || self.directory.join(format!("{base}.part")).try_exists()? {
            return Ok(None);
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(6))
            .read_timeout(Duration::from_secs(15))
            .default_headers(headers)
            .build()?;
        let source = Source { client, url };
        let mut retries = 0;
        let (probe, size) = loop {
            let probe = tokio::select! {
                biased;
                _=self.cancel.cancelled()=>bail!("Operation interrupted"),
                result=source.get(0,1,expected,None)=>result,
            };
            match probe {
                Ok(response) => break response,
                Err(Issue::Unsupported | Issue::Retry(0, _)) => return Ok(None),
                Err(Issue::Retry(code, wait)) => self.retry(&mut retries, code, wait).await?,
            }
        };
        if expected.is_none() {
            crate::storage::before_download(self.app, self.task, size)?;
        }
        let original = self.app.db.task(&self.task.id)?;
        let stage = |phase: &str| {
            if original.status == "downloading" && original.stage != "downloading_pair" {
                self.app
                    .set_stage(&original.id, "downloading", phase, None)?;
            }
            Ok::<_, anyhow::Error>(())
        };
        if probe.status() == 200 {
            // The server ignored Range. Use this one full response, never append it.
            stage("downloading_whole")?;
            let file = self.whole(probe, size, output).await?;
            if file.is_none() {
                self.report(0, size, "checkpoint");
                stage(&original.stage)?;
            }
            return Ok(file);
        }
        let tag = strong_tag(probe.headers())
            .context("HTTP range has no strong ETag")?
            .clone();
        drop(probe);
        let version = hex::encode(
            Sha256::new()
                .chain_update(tag.as_bytes())
                .chain_update(size.to_be_bytes())
                .chain_update(block_size(size).to_be_bytes())
                .finalize(),
        );
        let path = self
            .directory
            .join(format!(".http-{}-{version}.{ext}", self.index));
        let (partial_path, token) = (path.clone(), self.cancel.clone());
        if path.try_exists()? {
            stage("downloading_verify")?;
        }
        let mut partial =
            spawn_blocking(move || Partial::open(&partial_path, size, &token)).await??;
        let mut lanes = if retries == 0 {
            self.lanes.min(8) as usize
        } else {
            1
        };
        stage("downloading_ranges")?;
        self.app.log_task(
            &self.task.id,
            "info",
            &format!(
                "Parallel HTTP transfer: {lanes} connections, {} verified bytes available",
                partial.bytes
            ),
        )?;
        while partial.bytes < size {
            let received = AtomicU64::new(partial.bytes);
            let mut reported = None;
            let block = block_size(size);
            let mut missing: Vec<_> = partial
                .saved
                .iter()
                .enumerate()
                .filter_map(|(i, &saved)| {
                    let index = i as u64;
                    let limit = block.min(size - index * block);
                    (u64::from(saved) < limit).then_some(Pending {
                        index,
                        saved,
                        data: Vec::new(),
                    })
                })
                .collect();
            let mut waiting = missing.iter_mut();
            let mut jobs = stream::FuturesUnordered::new();
            for piece in waiting.by_ref().take(lanes) {
                jobs.push(source.piece(piece, size, &tag, &received));
            }
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let piece = tokio::select! {
                    biased;
                    _=self.cancel.cancelled()=>Err(Issue::Retry(0, None)),
                    _=tick.tick()=>{
                        let count=received.load(Ordering::Relaxed);
                        if reported!=Some(count) {
                            self.report(count,size,"downloading");
                            reported=Some(count);
                        }
                        continue
                    },
                    result=jobs.next()=>result.context("Incomplete HTTP transfer")?,
                };
                match piece {
                    Ok((index, bytes)) => {
                        if let Some(piece) = waiting.next() {
                            jobs.push(source.piece(piece, size, &tag, &received));
                        }
                        partial =
                            spawn_blocking(move || partial.write(index, bytes, size)).await??;
                        if partial.bytes == size {
                            break;
                        }
                    }
                    Err(Issue::Unsupported) => {
                        drop(jobs);
                        self.report(0, size, "checkpoint");
                        stage(&original.stage)?;
                        self.app.log_task(&self.task.id,"warning","HTTP ranges changed. Retrying with yt-dlp without using the conflicting blocks")?;
                        return Ok(None);
                    }
                    Err(Issue::Retry(code, wait)) => {
                        drop(jobs);
                        partial =
                            spawn_blocking(move || partial.checkpoint(missing, size)).await??;
                        self.report(partial.bytes, size, "checkpoint");
                        ensure!(!self.cancel.is_cancelled(), "Operation interrupted");
                        self.retry(&mut retries, code, wait).await?;
                        lanes = if code == 429 { 1 } else { lanes.div_ceil(2) };
                        break;
                    }
                }
            }
        }
        self.report(size, size, "finished");
        Ok(Some(path))
    }

    fn report(&self, bytes: u64, size: u64, status: &str) {
        let value = json!({"status":status,"downloaded_bytes":bytes,"total_bytes":size});
        (self.progress)(false, &format!("HU_PROGRESS:{value}"));
    }

    async fn whole(
        &self,
        mut response: Response,
        size: u64,
        output: PathBuf,
    ) -> Result<Option<PathBuf>> {
        let file = tempfile::NamedTempFile::new_in(self.directory)?;
        let mut writer = tokio::io::BufWriter::with_capacity(
            256 * 1024,
            tokio::fs::File::from_std(file.as_file().try_clone()?),
        );
        let mut received = 0;
        let mut last = Instant::now();
        loop {
            let chunk = tokio::select! {
                biased;
                _=self.cancel.cancelled()=>{
                    self.report(0, size, "checkpoint");
                    bail!("Operation interrupted")
                },
                value=response.chunk()=>value,
            };
            let chunk = match chunk {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => return Ok(None),
            };
            received += chunk.len() as u64;
            if received > size {
                return Ok(None);
            }
            writer.write_all(&chunk).await?;
            if last.elapsed() >= Duration::from_millis(200) {
                self.report(received, size, "downloading");
                last = Instant::now();
            }
        }
        if received != size {
            return Ok(None);
        }
        writer.flush().await?;
        writer.get_ref().sync_all().await?;
        drop(writer);
        ensure!(!self.cancel.is_cancelled(), "Operation interrupted");
        file.persist_noclobber(&output)?;
        self.report(size, size, "finished");
        Ok(Some(output))
    }

    async fn retry(&self, retries: &mut u32, code: u16, server_wait: Option<u64>) -> Result<()> {
        let reason = if code == 0 {
            "Incomplete HTTP transfer".into()
        } else {
            format!("HTTP Error {code}")
        };
        let delay = server_wait
            .unwrap_or(0)
            .max(if *retries == 0 { 1 } else { 3 });
        ensure!(
            delay <= 60,
            "{reason}. Retry after {delay} seconds. Verified blocks were kept"
        );
        ensure!(
            *retries < 2,
            "{reason}. Retry limit reached. Verified blocks were kept"
        );
        *retries += 1;
        self.app.log_task(
            &self.task.id,
            "warning",
            &format!("{reason}. Retry {retries}/2 in {delay}s with fewer connections"),
        )?;
        super::retry_wait(
            self.app,
            Some(self.task),
            self.cancel,
            Duration::from_secs(delay),
            *retries,
            code == 429,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators_and_special_transport_options_never_get_silently_discarded() {
        let mut headers = HeaderMap::new();
        for tag in ["", "abc", "\"\"", "W/\"abc\"", "\"a b\"", "\"a\",\"b\""] {
            headers.insert(ETAG, HeaderValue::from_str(tag).unwrap());
            assert!(strong_tag(&headers).is_none(), "{tag}");
        }
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        assert!(strong_tag(&headers).is_some());
        headers.append(ETAG, HeaderValue::from_static("\"v2\""));
        assert!(strong_tag(&headers).is_none());
        for special in [
            json!({"fragments":[]}),
            json!({"has_drm":true}),
            json!({"manifest_url":"https://example.test/manifest"}),
            json!({"downloader_options":{"http_chunk_size":42}}),
            json!({"http_headers":{"Range":"bytes=3-"}}),
            json!({"http_headers":{"X-Custom":"fixture"}}),
            json!({"cookies":"fixture"}),
        ] {
            assert!(source_headers(&special, &Value::Null).is_none());
            assert!(source_headers(&Value::Null, &special).is_none());
        }
        let headers = source_headers(
            &json!({"http_headers":{"Accept-Encoding":"gzip","User-Agent":"fallback"}}),
            &json!({"http_headers":{"user-agent":"specific"}}),
        )
        .unwrap();
        assert_eq!(headers[USER_AGENT], "specific");
        assert_eq!(headers[ACCEPT_ENCODING], "identity");
    }

    #[test]
    fn range_totals_require_a_single_exact_interval_and_bounded_size() {
        let mut headers = HeaderMap::new();
        for value in [
            "bytes 1-1/42",
            "bytes 0-1/42",
            "bytes 0-0/*",
            "bytes 0-0/+42",
            "bytes 0-0/18446744073709551616",
            "bytes 0-0/40, bytes 1-1/40",
        ] {
            headers.insert(CONTENT_RANGE, HeaderValue::from_str(value).unwrap());
            assert_eq!(range_length(&headers, "0-0"), None, "{value}");
        }
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/9123456"));
        assert_eq!(range_length(&headers, "0-0"), Some(9123456));
        headers.append(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/9123456"));
        assert_eq!(range_length(&headers, "0-0"), None);
        for (size, accepted) in [
            (8 * MIB - 1, false),
            (8 * MIB, true),
            (512 * 1024 * MIB, true),
            (512 * 1024 * MIB + 1, false),
            (u64::MAX, false),
        ] {
            assert_eq!(supported_size(size), accepted);
        }
    }

    #[test]
    fn retry_delays_handle_seconds_dates_and_obsolete_deadlines() {
        for seconds in [0, 1, 60, 61, 3600, u32::MAX as u64] {
            assert_eq!(retry_after(&seconds.to_string()), Some(seconds));
        }
        let future = chrono::Utc::now() + chrono::Duration::minutes(10);
        assert!((595..=600).contains(
            &retry_after(&future.format("%a, %d %b %Y %H:%M:%S GMT").to_string()).unwrap()
        ));
        assert_eq!(retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), Some(0));
        assert_eq!(retry_after("tomorrow"), None);
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(96))]
        #[test]
        fn a_torn_prefix_invalidates_only_its_own_block(
            count in 1usize..65536, index in 0u64..4, damage in 0u8..4
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("movie.mp4");
            let cancel = CancellationToken::new();
            let size = 8 * MIB + 17;
            let block = block_size(size);
            let file = Partial::open(&path, size, &cancel).unwrap()
                .write(4, vec![43; 17], size).unwrap()
                .write(index, vec![71; count], size).unwrap();
            drop(file);
            let (file, position) = match damage {
                0 => (path.clone(), index * block + (count - 1) as u64),
                1 => (path.with_extension("map"), index * 32),
                2 => (path.with_extension("map"), 5 * 32 + index * 4),
                _ => (path.clone(), 0),
            };
            if damage < 3 {
                let mut bytes = File::options().read(true).write(true).open(file).unwrap();
                bytes.seek(SeekFrom::Start(position)).unwrap();
                let mut byte = [0];
                bytes.read_exact(&mut byte).unwrap();
                bytes.seek(SeekFrom::Start(position)).unwrap();
                bytes.write_all(&[byte[0] ^ 1]).unwrap();
            }
            let fresh = Partial::open(&path,size,&cancel).unwrap();
            let expected = if damage == 3 {count as u64} else {0};
            proptest::prop_assert_eq!(fresh.bytes, 17 + expected);
            proptest::prop_assert_eq!(fresh.saved[index as usize],expected as u32);
            proptest::prop_assert_eq!(fresh.saved[4],17);
        }
    }

    proptest::proptest! {
        #[test]
        fn each_byte_has_one_complete_block_and_no_out_of_bounds_reads(
            length in 8*MIB..=MAX_BLOCKS*8*MIB, candidate in proptest::num::u64::ANY,
        ){
            let block=block_size(length);
            let point=candidate%length;
            let index=point/block;
            let lo=index*block;
            let hi=(lo+block).min(length);
            proptest::prop_assert!((lo..hi).contains(&point));
            proptest::prop_assert!(hi<=length && index<length.div_ceil(block));
            proptest::prop_assert!(hi==length || hi==(index+1)*block);
            proptest::prop_assert!((2*MIB..=8*MIB).contains(&block) && length.div_ceil(block)<=MAX_BLOCKS);
        }
    }
}
