use super::*;
use std::time::Duration;

async fn batch_app(root: &std::path::Path) -> Result<Arc<App>> {
    let bundled = root.join("tools");
    std::fs::create_dir(&bundled)?;
    for name in ["yt-dlp", "ffmpeg", "ffprobe", "qjs"] {
        std::fs::write(
            bundled.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
            name,
        )?;
    }
    App::open(AppConfig {
        tool_dir: Some(bundled),
        ..tests::test_config(root, "downloads")
    })
    .await
}

#[tokio::test]
async fn manual_format_can_be_saved_and_probed_before_a_selection_is_required() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(tests::test_config(root.path(), "downloads")).await?;
    let options = json!({"contentMode":"manual", "collectionMode":"single"});
    let settings = app
        .command(
            "settings.save",
            json!({"settings":{"downloadOptions":options}}),
        )
        .await?;
    assert_eq!(settings["downloadOptions"]["contentMode"], "manual");
    assert_eq!(app.research_options()?["contentMode"], "video");
    let _metadata = app.metadata.acquire_many(3).await?;
    let url = "https://example.test/video.mp4";
    for command in ["probe.collection", "probe.video"] {
        let probe = app.command(
            command,
            json!({"url":url, "options":options, "requestId":command}),
        );
        tokio::pin!(probe);
        assert!(futures_util::poll!(&mut probe).is_pending());
        app.command("probe.cancel", json!({"id":command})).await?;
        assert_eq!(
            probe.await.unwrap_err().to_string(),
            "Operation interrupted"
        );
    }
    let message = "Manual mode requires an explicitly selected format";
    let result = app
        .command("tasks.add", json!({"urls":[url], "options":options}))
        .await;
    assert_eq!(result.unwrap_err().to_string(), message);
    let result = app
        .command(
            "tasks.add",
            json!({"plans":[{"url":url,"options":options}]}),
        )
        .await?;
    assert_eq!(result["issues"][0]["error"], message);
    assert!(app.db.tasks()?.is_empty());
    app.shutdown().await
}

#[tokio::test]
async fn download_plans_preserve_each_success_failure_and_alias_in_input_order() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = batch_app(root.path()).await?;
    let _metadata = app.metadata.clone().acquire_many_owned(3).await?;
    for failed in 0..3 {
        let urls = [
            format!("https://youtu.be/test{failed:07}"),
            format!("https://www.youtube.com/watch?v=test{failed:07}"),
            format!("https://example.test/{failed}.mp4"),
        ];
        let plans = ["best", "720p", "worst"].into_iter().zip(&urls).enumerate().map(|(index, (quality, url))| {
            json!({"url":url,"options":{"quality":if index == failed {"invalid"} else {quality},"collectionMode":"single"}})
        }).collect::<Vec<_>>();
        let reply = app.command("tasks.add", json!({"plans":plans})).await?;
        assert_eq!(reply["cancelled"], false);
        assert_eq!(reply["issues"].as_array().unwrap().len(), 1);
        assert_eq!(reply["issues"][0]["url"], urls[failed]);
        let ids = reply["ids"].as_array().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(reply["results"][0]["action"], "added");
        assert_eq!(ids[0] == ids[1], failed == 2);
        assert_eq!(
            reply["results"][1]["action"],
            if failed == 2 { "existing" } else { "added" }
        );
        let surviving: Vec<_> = (0..3).filter(|i| *i != failed).collect();
        for (position, id) in ids.iter().enumerate() {
            let original = surviving[if failed == 2 { 0 } else { position }];
            let task = app.command("tasks.get", json!({"id":id})).await?;
            assert_eq!(task["url"], urls[original]);
            assert_eq!(
                task["options"]["quality"],
                ["best", "720p", "worst"][original]
            );
        }
    }
    app.shutdown().await
}

#[tokio::test]
async fn download_plan_cancellation_keeps_only_the_in_flight_prefix() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = batch_app(root.path()).await?;
    let _metadata = app.metadata.clone().acquire_many_owned(3).await?;
    let request = |id: &str| json!({"requestId":id,"plans":[{"url":"https://example.test/first.mp4"},{"url":"https://example.test/second.mp4"}]});
    let cancel = |id: &str| app.command("probe.cancel", json!({"id":id, "pendingBatch":true}));
    cancel("early").await?;
    let reply = app.command("tasks.add", request("early")).await?;
    assert_eq!(
        reply,
        json!({"ids":[],"results":[],"issues":[],"cancelled":true})
    );

    let tools = app.tool_update_lock.lock().await;
    let adding = app.command("tasks.add", request("active"));
    tokio::pin!(adding);
    assert!(futures_util::poll!(&mut adding).is_pending());
    cancel("active").await?;
    drop(tools);
    let reply = adding.await?;
    assert_eq!(reply["cancelled"], true);
    assert_eq!(reply["ids"].as_array().unwrap().len(), 1);
    let snapshot = app
        .command("snapshot", json!({"includeTools":false}))
        .await?;
    assert_eq!(snapshot["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        snapshot["tasks"][0]["url"],
        "https://example.test/first.mp4"
    );
    app.shutdown().await
}

#[tokio::test]
async fn alias_in_the_same_request_does_not_restart_a_task_that_already_failed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(tests::test_config(root.path(), "downloads")).await?;
    let mut task = tests::paused_task(Default::default());
    task.url = "https://youtu.be/test1234567".into();
    task.status = "failed".into();
    app.db.insert_task(&task)?;
    let alias = "https://www.youtube.com/watch?v=test1234567";
    let result = app
        .queue_media_download(
            alias.into(),
            &download_key(alias)?,
            &DownloadOptions::default(),
            &mut None,
            Some(&task.id),
        )
        .await?;
    assert_eq!(
        result,
        json!({"id":task.id,"status":"failed","action":"existing"})
    );
    assert_eq!(app.db.task(&task.id)?.url, task.url);
    app.shutdown().await
}

#[tokio::test]
async fn admission_already_in_progress_reports_saved_task_during_shutdown() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(tests::test_config(root.path(), "downloads")).await?;
    app.closing.store(true, Ordering::Release);
    let result = app
        .admit_download(
            "media",
            "https://example.test/video.mp4".into(),
            DownloadOptions::default(),
            None,
            HashMap::new(),
        )
        .await?;
    assert_eq!(result["action"], "added");
    assert_eq!(app.db.task(text(&result, "id"))?.status, "queued");
    assert!(app.runners.lock().unwrap().is_empty());
    app.shutdown().await
}

#[tokio::test]
async fn unreadable_download_credentials_preserve_stopped_tasks_and_partial_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = batch_app(root.path()).await?;
    std::fs::write(
        app.config
            .data_dir
            .join("credentials")
            .join(format!("{}.json", uuid::Uuid::new_v4())),
        b"truncated cookie record",
    )?;
    for kind in ["media", "assets"] {
        for status in ["failed", "processing_failed", "cancelled"] {
            let mut task = tests::paused_task(Default::default());
            task.kind = kind.into();
            task.status = status.into();
            task.url = format!("https://example.test/{kind}-{status}.mp4");
            app.db.insert_task(&task)?;
            let directory = app.config.data_dir.join("tasks").join(&task.id);
            std::fs::create_dir_all(&directory)?;
            let partial = directory.join("download.part");
            std::fs::write(&partial, b"keep downloaded bytes")?;
            let plan = json!({"url":task.url,"assets":["thumbnail"]});
            if kind == "media" {
                let report = app.command("tasks.add", json!({"plans":[plan]})).await?;
                assert_eq!(report["issues"][0]["url"], task.url);
            } else {
                assert!(app.research_download_assets(&plan).await.is_err());
            }
            assert_eq!(app.db.task(&task.id)?.status, status);
            assert_eq!(std::fs::read(partial)?, b"keep downloaded bytes");
        }
    }
    app.shutdown().await
}

#[tokio::test]
async fn collection_expansion_does_not_block_queue_controls() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = App::open(crate::tests::test_config(root.path(), "downloads")).await?;
    let task = tests::paused_task(Default::default());
    app.db.insert_task(&task)?;
    let network = app.metadata.acquire_many(3).await?;
    let adding = app.command(
        "tasks.add",
        json!({"urls":["https://example.test/playlist"],"options":{"collectionMode":"all"}}),
    );
    tokio::pin!(adding);
    assert!(futures_util::poll!(&mut adding).is_pending());
    tokio::time::timeout(
        Duration::from_secs(1),
        app.command("tasks.cancel", json!({"id":task.id})),
    )
    .await??;
    assert_eq!(app.db.task(&task.id)?.status, "cancelled");
    app.shutdown_token.cancel();
    assert!(adding.await.is_err());
    drop(network);
    app.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn batch_add_deduplicates_aliases_and_preserves_active_tasks_with_linear_reads() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let app = App::open(crate::tests::test_config(root.path(), "downloads")).await?;
    let mut ids = Vec::new();
    let mut urls = Vec::new();
    for index in 0..80 {
        let video_id = format!("video{index:06}");
        let mut task = tests::paused_task(Default::default());
        task.url = format!("https://www.youtube.com/watch?v={video_id}&list=one");
        task.options.quality = "best".into();
        app.db.insert_task(&task)?;
        ids.push(task.id.clone());
        urls.push(task.url.clone());
        urls.push(format!("https://youtu.be/{video_id}"));
        if index == 0 {
            let mut completed = task.clone();
            completed.id = uuid::Uuid::new_v4().to_string();
            completed.stage("completed", "completed", Some(100.0));
            app.db.insert_task(&completed)?;
            let mut conversion = task;
            conversion.id = uuid::Uuid::new_v4().to_string();
            conversion.conversion = true;
            app.db.insert_task(&conversion)?;
        }
    }
    let reads = app.db.task_read_count();
    let result = app
        .command(
            "tasks.add",
            json!({"urls":urls,"options":{"quality":"worst"},"report":true}),
        )
        .await?;
    let reads = app.db.task_read_count() - reads;
    assert_eq!(result["ids"], json!(ids));
    assert_eq!(result["results"].as_array().unwrap().len(), 80);
    assert!(
        result["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|result| { result["action"] == "existing" && result["status"] == "paused" })
    );
    assert!(reads <= 81, "batch performed {reads} individual task reads");
    assert_eq!(app.db.tasks()?.len(), 82);
    assert_eq!(app.db.task(&ids[0])?.options.quality, "best");
    app.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn duplicate_requests_follow_kind_and_current_url_across_updates_and_restart() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = tests::test_config(root.path(), "downloads");
    let app = App::open(config.clone()).await?;
    let metadata = app.metadata.clone().acquire_many_owned(3).await?;
    let urls = [
        "https://www.youtube.com/watch?v=abcdefghijk&list=sample",
        "https://youtu.be/abcdefghijk#preview",
        "https://m.youtube.com/shorts/abcdefghijk/",
        "https://www.youtube.com/live/abcdefghijk",
    ];
    let mut older = tests::paused_task(Default::default());
    older.url = urls[0].into();
    app.db.insert_task(&older)?;
    let mut latest = tests::paused_task(Default::default());
    latest.url = urls[1].into();
    app.db.insert_task(&latest)?;
    let mut completed = tests::paused_task(Default::default());
    completed.url = urls[2].into();
    completed.stage("completed", "completed", Some(100.0));
    app.db.insert_task(&completed)?;
    let mut assets = tests::paused_task(Default::default());
    assets.url = urls[3].into();
    assets.kind = "assets".into();
    app.db.insert_task(&assets)?;
    let request = json!({"urls":urls,"report":true});
    let assert_reused = |report: Value, id: &str| {
        assert_eq!(
            report,
            json!({"ids":[id],"results":[{"id":id,"action":"existing","status":"paused"}]})
        );
    };
    assert_reused(app.command("tasks.add", request.clone()).await?, &latest.id);
    latest.conversion = true;
    app.db.save_task(&latest)?;
    assert_reused(app.command("tasks.add", request.clone()).await?, &older.id);
    latest.conversion = false;
    latest.url = "https://example.test/another-video".into();
    app.db.save_task(&latest)?;
    assert_reused(app.command("tasks.add", request.clone()).await?, &older.id);
    assert_reused(
        app.command("tasks.add", json!({"urls":[latest.url],"report":true}))
            .await?,
        &latest.id,
    );
    app.command("tasks.delete", json!({"id":older.id})).await?;
    latest.url = urls[2].into();
    app.db.save_task(&latest)?;
    app.shutdown().await?;
    drop(metadata);
    drop(app);

    let app = App::open(config).await?;
    let _metadata = app.metadata.clone().acquire_many_owned(3).await?;
    assert_reused(app.command("tasks.add", request).await?, &latest.id);
    for url in urls {
        let result = app
            .research_download_assets(&json!({"url":url,"assets":["description"]}))
            .await?;
        assert_eq!(result["taskIds"], json!([assets.id]));
        assert_eq!(result["results"][0]["action"], "existing");
    }
    app.shutdown().await
}
