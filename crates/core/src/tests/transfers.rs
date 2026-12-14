//! Loopback origin for reproducible transfer and interruption tests. No public media.
use crate::{
    App, download,
    tests::{native_config, paused_task, test_config},
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MIB: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Behavior {
    Ranges,
    Ignore,
    BrokenFirst,
    ThrottleOnce,
    UnavailableOnce,
    TooLong,
    Weak,
    Changed,
    WrongInterval,
}

struct Origin {
    data: Vec<u8>,
    behavior: Behavior,
    pace: usize,
    requests: Mutex<Vec<(usize, usize)>>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

struct Server {
    url: String,
    origin: Arc<Origin>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl Server {
    async fn start(size: usize, behavior: Behavior, pace: usize) -> Result<Self> {
        let mut data = vec![0; size];
        for (index, chunk) in data.chunks_mut(8).enumerate() {
            let byte = (index as u64)
                .wrapping_mul(0x9e3779b97f4a7c15)
                .to_be_bytes();
            chunk.copy_from_slice(&byte[..chunk.len()]);
        }
        Self::from_data(data, behavior, pace).await
    }

    async fn from_data(data: Vec<u8>, behavior: Behavior, pace: usize) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let origin = Arc::new(Origin {
            data,
            behavior,
            pace,
            requests: Mutex::default(),
            active: AtomicUsize::default(),
            peak: AtomicUsize::default(),
        });
        let serving = origin.clone();
        let handle = tokio::spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            while let Ok((socket, _)) = listener.accept().await {
                let state = serving.clone();
                sockets.spawn(async move {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(30), state.reply(socket)).await;
                });
                while sockets.try_join_next().is_some() {}
            }
        });
        Ok(Self {
            url,
            origin,
            handle,
        })
    }
}

impl Origin {
    async fn reply(&self, mut socket: TcpStream) -> Result<()> {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            ensure!(request.len() < 16384 && socket.read_buf(&mut request).await? > 0);
        }
        let request = std::str::from_utf8(&request)?;
        let get = request.starts_with("GET ");
        let header = |key: &str| {
            request.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(key).then(|| value.trim())
            })
        };
        let size = self.data.len();
        let requested =
            header("Range").and_then(|range| range.strip_prefix("bytes=")?.split_once('-'));
        let (start, end, status) = match requested {
            Some((lo, hi)) if self.behavior != Behavior::Ignore => {
                let start = lo.parse::<usize>()?;
                let end = hi
                    .parse::<usize>()
                    .map(|n| n.saturating_add(1).min(size))
                    .unwrap_or(size);
                ensure!(start < end);
                (
                    start,
                    end,
                    format!(
                        "206 Partial Content\r\nContent-Range: bytes {start}-{}/{size}",
                        end - 1
                    ),
                )
            }
            _ => (0, size, "200 OK".into()),
        };
        let first = {
            let mut requests = self.requests.lock().unwrap();
            requests.push((start, end));
            requests.len() == 1
        };
        let attempt = header("If-Range");
        if let Some(tag) = attempt
            && tag != "\"fixture-v1\""
        {
            socket
                .write_all(b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\n\r\n")
                .await?;
            return Ok(());
        }
        if self.behavior == Behavior::UnavailableOnce && first {
            socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\n\r\n").await?;
            return Ok(());
        }
        if self.behavior == Behavior::TooLong || self.behavior == Behavior::ThrottleOnce && first {
            let wait = if self.behavior == Behavior::TooLong {
                600
            } else {
                1
            };
            socket.write_all(format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: {wait}\r\nContent-Length: 0\r\n\r\n").as_bytes()).await?;
            return Ok(());
        }
        let tag = match self.behavior {
            Behavior::Weak => "W/\"fixture-v1\"",
            Behavior::Changed if attempt.is_some() => "\"fixture-v2\"",
            _ => "\"fixture-v1\"",
        };
        let status = if self.behavior == Behavior::WrongInterval && attempt.is_some() {
            format!("206 Partial Content\r\nContent-Range: bytes 1-2/{size}")
        } else {
            status
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nETag: {tag}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            end - start
        );
        socket.write_all(head.as_bytes()).await?;
        if !get {
            return Ok(());
        }
        if self.behavior == Behavior::BrokenFirst
            && start == 0
            && end > 1
            && self
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|&&r| r == (start, end))
                .count()
                == 1
        {
            socket.write_all(&self.data[..4096]).await?;
            return Ok(());
        }
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        struct Guard<'a>(&'a AtomicUsize);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = Guard(&self.active);
        let began = Instant::now();
        let mut sent = 0;
        for chunk in self.data[start..end].chunks(64 * 1024) {
            sent += chunk.len();
            if self.pace > 0 {
                tokio::time::sleep_until(
                    began + Duration::from_secs_f64(sent as f64 / self.pace as f64),
                )
                .await;
            }
            socket.write_all(chunk).await?;
        }
        socket.shutdown().await?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plain_http_downloads_validate_ranges_retry_and_respect_throttling() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(test_config(root.path(), "downloads")).await?;
    for behavior in [
        Behavior::Ranges,
        Behavior::Ignore,
        Behavior::BrokenFirst,
        Behavior::ThrottleOnce,
        Behavior::UnavailableOnce,
        Behavior::TooLong,
        Behavior::Weak,
        Behavior::Changed,
        Behavior::WrongInterval,
    ] {
        let server = Server::start(8 * MIB + 27, behavior, 0).await?;
        let (task, info) = server.task(&app)?;
        let mut events = app.subscribe();
        let before = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            download::transfer(&app, task, info, &CancellationToken::new()),
        )
        .await?;
        let requests = server.origin.requests.lock().unwrap();
        match behavior {
            Behavior::TooLong => {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("429") && error.contains("600"), "{error}");
                assert_eq!(requests.len(), 1);
            }
            Behavior::Weak | Behavior::Changed | Behavior::WrongInterval => {
                // This fixture has no external downloader. Invalid ranges must use that fallback.
                assert!(
                    format!("{:#}", result.unwrap_err()).contains("no frozen yt-dlp"),
                    "{behavior:?}"
                );
                assert!(!requests.is_empty());
            }
            _ => {
                let manifest = result?;
                assert_eq!(manifest.files.len(), 1);
                assert!(
                    std::fs::read(&manifest.files[0].path)? == server.origin.data,
                    "{behavior:?}"
                );
                if behavior == Behavior::Ignore {
                    assert_eq!(requests.len(), 1);
                } else {
                    assert!(requests.iter().any(|&(start, _)| start > 0));
                }
                if matches!(behavior, Behavior::ThrottleOnce | Behavior::UnavailableOnce) {
                    assert!(before.elapsed() >= Duration::from_secs(1));
                    let reason = if behavior == Behavior::ThrottleOnce {
                        "limited"
                    } else {
                        "network"
                    };
                    let stage = format!("downloading_retry_1_{reason}");
                    let mut waiting = false;
                    let mut active = false;
                    while let Ok(event) = events.try_recv() {
                        if event.data["stage"] == stage {
                            assert!(event.data["speed"].is_null() && event.data["eta"].is_null());
                            waiting = true;
                        }
                        if waiting && event.data["stage"] == "downloading_ranges" {
                            active = true;
                        }
                    }
                    assert!(waiting && active, "retry state missing for {behavior:?}");
                    assert_eq!(server.origin.peak.load(Ordering::SeqCst), 1);
                }
                if behavior == Behavior::BrokenFirst {
                    assert_eq!(
                        requests
                            .iter()
                            .filter(|&&(lo, hi)| lo == 0 && hi > 1)
                            .count(),
                        1
                    );
                    assert!(
                        requests.contains(&(4096, 2 * MIB)),
                        "repeated a saved partial block"
                    );
                }
            }
        }
    }
    app.shutdown().await
}

impl Server {
    fn task(&self, app: &App) -> Result<(crate::model::Task, serde_json::Value)> {
        let mut task = paused_task(Default::default());
        task.title = task.id.clone();
        task.options.write_thumbnail = false;
        task.options.write_info_json = false;
        task.options.format_id = "v".into();
        task.options.fragment_concurrent = 4;
        app.db.insert_task(&task)?;
        let info = json!({"id":task.id,"title":task.title,"extractor":"generic","extractor_key":"Generic",
            "webpage_url":task.url,"formats":[{"format_id":"v","url":format!("{}/v.mp4",self.url),
            "ext":"mp4","protocol":"http","vcodec":"h264","acodec":"aac","filesize":self.origin.data.len()}]});
        Ok((task, info))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_range_resumes_only_verified_blocks_after_restart() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = test_config(root.path(), "downloads");
    let app = App::open(config.clone()).await?;
    let server = Server::start(12 * MIB + 113, Behavior::Ranges, 4 * MIB).await?;
    let (mut task, info) = server.task(&app)?;
    task.options.fragment_concurrent = 2;
    let cancel = CancellationToken::new();
    let transfer = download::transfer(&app, task.clone(), info.clone(), &cancel);
    let interrupt = async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if server.origin.requests.lock().unwrap().len() >= 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        // Allow part of the next pair to arrive, without completing either.
        tokio::time::sleep(Duration::from_millis(160)).await;
        cancel.cancel();
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, interrupted) = tokio::join!(transfer, interrupt);
    interrupted?;
    assert!(format!("{:#}", outcome.unwrap_err()).contains("interrupted"));
    app.command("tasks.pause", json!({"id":task.id})).await?;
    let retained = app.db.task(&task.id)?.public()["downloadedBytes"]
        .as_u64()
        .unwrap_or_default() as usize;
    ensure!(
        retained > 4 * MIB && retained < 8 * MIB,
        "saved {retained} bytes, expected two blocks and partial progress"
    );
    app.shutdown().await?;
    drop(app);
    let sources = config.data_dir.join("tasks").join(&task.id).join("sources");
    // A checkpoint JSON file and the partial directory are siblings. Directory
    // enumeration order differs across file systems and source URL hashes.
    let mut directories = std::fs::read_dir(sources)?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir());
    let dir = directories.next().context("missing partial directory")?;
    ensure!(
        directories.next().is_none(),
        "unexpected additional transfer directory"
    );
    let part = std::fs::read_dir(dir)?
        .flatten()
        .find(|e| e.path().extension().is_some_and(|s| s == "mp4"))
        .context("missing data file")?;
    let mut data = std::fs::OpenOptions::new().write(true).open(part.path())?;
    std::io::Write::write_all(&mut data, b"not valid")?;
    drop(data);
    let app = App::open(config).await?;
    let saved = app.db.task(&task.id)?;
    assert_eq!(saved.status, "paused");
    server.origin.requests.lock().unwrap().clear();
    let manifest = download::transfer(&app, saved, info, &CancellationToken::new()).await?;
    assert!(std::fs::read(&manifest.files[0].path)? == server.origin.data);
    let requests = server.origin.requests.lock().unwrap().clone();
    assert!(requests.contains(&(0, 2 * MIB)), "damaged block was reused");
    assert!(
        !requests.contains(&(2 * MIB, 4 * MIB)),
        "intact block was downloaded twice"
    );
    let skipped: usize = requests
        .iter()
        .filter(|&&(lo, _)| lo > 0)
        .map(|&(lo, _)| lo % (2 * MIB))
        .sum();
    assert_eq!(
        skipped,
        retained - 4 * MIB,
        "did not resume byte-accurate partial blocks"
    );
    app.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires native yt-dlp; incorrect and unsupported HTTP range responses"]
async fn real_unsafe_ranges_use_the_existing_downloader_without_mixing_bytes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(native_config(root.path(), "downloads")).await?;
    let tools = app.freeze_tools().await?;
    for behavior in [Behavior::Weak, Behavior::Changed, Behavior::WrongInterval] {
        let server = Server::start(8 * MIB + 21, behavior, 0).await?;
        let (mut task, info) = server.task(&app)?;
        task.tools = tools.clone();
        let manifest = download::transfer(&app, task, info, &CancellationToken::new()).await?;
        assert!(std::fs::read(&manifest.files[0].path)? == server.origin.data);
        assert!(
            server
                .origin
                .requests
                .lock()
                .unwrap()
                .contains(&(0, server.origin.data.len()))
        );
    }
    app.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires native yt-dlp and FFmpeg; public direct link on loopback"]
async fn real_public_link_discovers_length_and_publishes_a_playable_video() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(native_config(root.path(), "downloads")).await?;
    public_clip(&app, None).await?;
    app.shutdown().await
}

async fn public_clip(app: &App, samples: Option<usize>) -> Result<()> {
    let fixtures = tempfile::tempdir()?;
    let input = fixtures.path().join("clip.mp4");
    let args = [
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=24:duration=8",
        "-c:v",
        "libx264",
        "-threads",
        "1",
        "-preset",
        "ultrafast",
        "-crf",
        "14",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([input.to_string_lossy().into()])
    .collect::<Vec<_>>();
    crate::process::run(
        &app.tool("ffmpeg")?,
        &args,
        None,
        &CancellationToken::new(),
        None,
    )
    .await?;
    let media = std::fs::read(&input)?;
    let len = media.len();
    ensure!(len >= 8 * MIB, "Direct video fixture is smaller than 8 MiB");
    let (hash, _) = download::hash_file(&input)?;
    let server = Server::from_data(media, Behavior::Ranges, 4 * MIB).await?;
    for round in 0..samples.unwrap_or(1) {
        server.origin.requests.lock().unwrap().clear();
        server.origin.peak.store(0, Ordering::SeqCst);
        let params = json!({"urls":[format!("{}/clip-{round}.mp4",server.url)],"options":{
            "writeThumbnail":false,"writeInfoJson":false,"encoder":"copy","fragmentConcurrent":4
        }});
        let begin = Instant::now();
        let ids: Vec<String> = serde_json::from_value(app.command("tasks.add", params).await?)?;
        let mut finished = crate::acceptance::wait_for(app, &ids, &["completed"]).await?;
        let elapsed = begin.elapsed().as_secs_f64();
        let task = finished.pop().context("No direct download was queued")?;
        ensure!(task.public()["downloadedBytes"] == len && task.public()["totalBytes"] == len);
        let output = task.output_path.context("Missing final video")?;
        ensure!(output.is_file());
        let args = [
            "-nostdin",
            "-loglevel",
            "error",
            "-xerror",
            "-i",
            &output.to_string_lossy(),
            "-f",
            "null",
            "-",
        ]
        .map(str::to_string);
        crate::process::run(
            &app.tool("ffmpeg")?,
            &args,
            None,
            &CancellationToken::new(),
            None,
        )
        .await?;
        let requests = server.origin.requests.lock().unwrap().clone();
        let peak = server.origin.peak.load(Ordering::SeqCst);
        if samples.is_some() {
            println!(
                "TRANSFER {}",
                json!({"case":"direct_task","sample":round,
            "bytes":len,"sha256":hash,"seconds":elapsed,"peak":peak,"requests":requests.len()})
            );
        } else {
            ensure!(
                requests.contains(&(0, 1)) && requests.iter().any(|&(start, _)| start > 0),
                "Generic URL never used the parallel path: {requests:?}"
            );
            ensure!(peak >= 2);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in local transfer benchmark with real frozen yt-dlp"]
async fn transfer_throughput() -> Result<()> {
    let Ok(samples) = std::env::var("HUIFA_TRANSFER_BENCH") else {
        return Ok(());
    };
    let root = tempfile::tempdir()?;
    let app = App::open(native_config(root.path(), "downloads")).await?;
    let tools = app.freeze_tools().await?;
    let samples = samples.parse::<usize>()?.clamp(1, 10);
    for (name, mode, size, pair) in [
        ("ranges", Behavior::Ranges, 16 * MIB + 131, false),
        ("split", Behavior::Ranges, 4 * MIB + 17, true),
        ("no_ranges", Behavior::Ignore, 8 * MIB + 97, false),
        ("interrupted", Behavior::BrokenFirst, 8 * MIB + 97, false),
    ] {
        let server = Server::start(size, mode, 4 * MIB).await?;
        for round in 0..samples {
            let mut task = paused_task(tools.clone());
            task.title = format!("{name}-{round}");
            task.options.write_thumbnail = false;
            task.options.write_info_json = false;
            task.options.fragment_concurrent = 4;
            task.options.video_format_id = "v".into();
            let mut formats = vec![json!({"format_id":"v","url":format!("{}/v.mp4",server.url),
                "ext":"mp4","protocol":"http","vcodec":"h264","height":720,"acodec":if pair{"none"}else{"aac"},"filesize":size})];
            if pair {
                task.options.audio_format_ids = vec!["a".into()];
                formats.push(json!({"format_id":"a","url":format!("{}/a.m4a",server.url),
                    "ext":"m4a","protocol":"http","vcodec":"none","acodec":"aac","filesize":size}));
            }
            app.db.insert_task(&task)?;
            let info = json!({"id":task.id,"title":task.title,"extractor":"generic","extractor_key":"Generic","webpage_url":task.url,"formats":formats});
            server.origin.requests.lock().unwrap().clear();
            server.origin.peak.store(0, Ordering::SeqCst);
            let start = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(45),
                download::transfer(&app, task, info, &CancellationToken::new()),
            )
            .await
            .context("local transfer timeout")??;
            let elapsed = start.elapsed().as_secs_f64();
            ensure!(result.files.len() == if pair { 2 } else { 1 });
            for (index, source) in result.files.iter().enumerate() {
                ensure!(source.format_id == ["v", "a"][index] && source.size == size as u64);
                ensure!(
                    std::fs::read(&source.path)? == server.origin.data,
                    "inconsistent source bytes"
                );
            }
            println!(
                "TRANSFER {}",
                json!({"case":name,"sample":round,"seconds":elapsed,"bytes":size*result.files.len(),
                "peak":server.origin.peak.load(Ordering::SeqCst),"requests":server.origin.requests.lock().unwrap().len()})
            );
        }
    }
    public_clip(&app, Some(samples)).await?;
    app.shutdown().await
}
