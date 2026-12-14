#[cfg(test)]
mod acceptance;
pub mod access;
mod assets;
mod availability;
pub mod backup;
pub mod browser;
mod compression;
mod cover;
mod credentials;
mod data_lock;
mod db;
mod destination;
mod download;
mod download_directory;
pub(crate) mod model;
#[cfg(test)]
mod performance;
pub mod process;
mod processing;
pub mod releases;
pub mod research;
mod resources;
mod sites;
mod state_sync;
mod storage;
#[cfg(test)]
mod task_add_tests;
mod task_logs;
mod thumbnail;
mod tools;
#[cfg(test)]
#[path = "tests/transfers.rs"]
mod transfer_tests;
mod workflow;

use anyhow::{Context, Result, bail, ensure};
use db::Database;
pub use model::{AppConfig, CompressionOptions, DownloadOptions, Event, redact_url};
use model::{Task, text, validate_url};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{
    sync::{Notify, Semaphore, broadcast},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

struct Runtime {
    generation: u64,
    cancel: CancellationToken,
    finish_capture: CancellationToken,
    handle: JoinHandle<()>,
}

type SlotQueues = HashMap<&'static str, VecDeque<SlotWaiter>>;

struct SlotWaiter {
    id: String,
    priority: u64,
    ticket: u64,
    changed: Arc<Notify>,
}
impl SlotWaiter {
    fn order(&self) -> (Reverse<u64>, u64) {
        (Reverse(self.priority), self.ticket)
    }
}

fn update_slot(queue: &mut VecDeque<SlotWaiter>, update: impl FnOnce(&mut VecDeque<SlotWaiter>)) {
    let previous = queue
        .front()
        .map(|waiter| (waiter.ticket, waiter.changed.clone()));
    update(queue);
    let next = queue.front();
    if previous.as_ref().map(|(ticket, _)| *ticket) != next.map(|waiter| waiter.ticket) {
        if let Some((_, changed)) = previous {
            changed.notify_one();
        }
        if let Some(waiter) = next {
            waiter.changed.notify_one();
        }
    }
}

struct ProbeQuery<'a> {
    app: &'a App,
    id: Option<String>,
    token: CancellationToken,
}

#[derive(Default)]
struct RequestQueries {
    active: HashMap<String, CancellationToken>,
    cancelled_batches: VecDeque<String>,
}

struct QueuedSlot<'a> {
    app: &'a App,
    slot: &'static str,
    ticket: Option<u64>,
}
impl Drop for QueuedSlot<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            let mut queues = self.app.queued_slots.lock().unwrap();
            if let Some(queue) = queues.get_mut(self.slot) {
                update_slot(queue, |queue| {
                    queue.retain(|waiter| waiter.ticket != ticket)
                });
            }
        }
    }
}
impl Drop for ProbeQuery<'_> {
    fn drop(&mut self) {
        self.token.cancel();
        if let Some(id) = &self.id {
            self.app.request_queries.lock().unwrap().active.remove(id);
        }
    }
}

pub struct App {
    pub access: access::Access,
    pub(crate) config: AppConfig,
    download_directories: download_directory::DownloadDirectories,
    pub(crate) db: Database,
    pub(crate) credentials: credentials::CredentialStore,
    pub(crate) shutdown_token: CancellationToken,
    events: broadcast::Sender<Event>,
    event_history: Mutex<state_sync::History>,
    myself: OnceLock<Weak<Self>>,
    runners: Mutex<HashMap<String, Runtime>>,
    runner_generation: std::sync::atomic::AtomicU64,
    closing: AtomicBool,
    pub(crate) network: Arc<Semaphore>,
    pub(crate) metadata: Arc<Semaphore>,
    pub(crate) capture: Arc<Semaphore>,
    pub(crate) processor: Arc<Semaphore>,
    resources: resources::Resources,
    pub(crate) cover_state: crate::cover::CoverState,
    pub(crate) research_state: research::ResearchState,
    pub(crate) tool_update_lock: tokio::sync::Mutex<()>,
    pub(crate) publication_lock: tokio::sync::Mutex<()>,
    pub(crate) media_info_lock: tokio::sync::Mutex<()>,
    task_add_lock: tokio::sync::Mutex<()>,
    settings_lock: Mutex<()>,
    task_log_lock: Arc<Mutex<()>>,
    task_log_writer: task_logs::Writer,
    active_commands: AtomicUsize,
    commands_done: Notify,
    queued_slots: Mutex<SlotQueues>,
    request_queries: Mutex<RequestQueries>,
    _data_lock: std::fs::File,
}

impl App {
    pub async fn open(mut config: AppConfig) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&config.data_dir).with_context(|| {
            format!(
                "Could not create the application data folder {}",
                config.data_dir.display()
            )
        })?;
        config.data_dir = config.data_dir.canonicalize().with_context(|| {
            format!(
                "Could not resolve the application data folder {}",
                config.data_dir.display()
            )
        })?;
        let data_lock = data_lock::acquire(&config.data_dir)?;
        // Holding the directory lock ensures these files have no active users.
        download::clean_interrupted_files(&config.data_dir)?;
        backup::before_upgrade(&config.data_dir)
            .context("Could not prepare the application upgrade backup")?;
        let saved_download_directory = config
            .data_dir
            .join(download_directory::FILE_NAME)
            .try_exists()
            .context("Could not check the saved download folder configuration")?;
        if !saved_download_directory {
            std::fs::create_dir_all(&config.download_dir).with_context(|| {
                format!(
                    "Could not create the download folder {}",
                    config.download_dir.display()
                )
            })?;
        }
        config.download_dir = match config.download_dir.canonicalize() {
            Ok(path) => path,
            Err(_) if saved_download_directory => std::path::absolute(&config.download_dir)
                .context("Could not resolve the default download folder")?,
            Err(reason) => return Err(reason).context("Could not resolve the download folder"),
        };
        if let Some(tool_dir) = &config.tool_dir {
            config.tool_dir = Some(tool_dir.canonicalize().with_context(|| {
                format!(
                    "Could not resolve the runtime tools folder {}",
                    tool_dir.display()
                )
            })?);
        }
        std::fs::create_dir_all(config.data_dir.join("tasks"))
            .context("Could not create task storage")?;
        std::fs::create_dir_all(config.data_dir.join("assets"))
            .context("Could not create image storage")?;
        let db = Database::open(&config.data_dir.join("rust-core.sqlite3"))
            .context("Could not open the application database")?;
        let credentials = credentials::CredentialStore::open(&config.data_dir)
            .context("Could not open or migrate saved credentials")?;
        let access = access::Access::open(&config.data_dir)
            .context("Could not open the access password configuration")?;
        let download_directories =
            download_directory::DownloadDirectories::open(&config.data_dir, &config.download_dir)
                .context("Could not read the saved download folders")?;
        let (events, _) = broadcast::channel(1024);
        let task_log_lock = Arc::new(Mutex::new(()));
        let task_log_writer = task_logs::Writer::new(task_log_lock.clone())?;
        let app = Arc::new(Self {
            access,
            config,
            download_directories,
            db,
            credentials,
            shutdown_token: CancellationToken::new(),
            events,
            event_history: Default::default(),
            myself: OnceLock::new(),
            runners: Mutex::new(HashMap::new()),
            runner_generation: Default::default(),
            closing: AtomicBool::new(false),
            network: Arc::new(Semaphore::new(3)),
            metadata: Arc::new(Semaphore::new(3)),
            capture: Arc::new(Semaphore::new(1)),
            processor: Arc::new(Semaphore::new(2)),
            resources: Default::default(),
            cover_state: Default::default(),
            research_state: Default::default(),
            tool_update_lock: Default::default(),
            publication_lock: Default::default(),
            media_info_lock: Default::default(),
            task_add_lock: Default::default(),
            settings_lock: Default::default(),
            task_log_lock,
            task_log_writer,
            active_commands: AtomicUsize::new(0),
            commands_done: Notify::new(),
            queued_slots: Default::default(),
            request_queries: Default::default(),
            _data_lock: data_lock,
        });
        app.myself.set(Arc::downgrade(&app)).unwrap();
        let mut settings = app.db.settings().context("Could not read saved settings")?;
        if settings["downloadOptions"]["filenameTemplate"] == "%(title)s [%(id)s].%(ext)s" {
            settings["downloadOptions"]["filenameTemplate"] = json!("%(title)s.%(ext)s");
            app.db
                .save_settings(&settings)
                .context("Could not migrate saved filename settings")?;
        }
        let mut restored_tasks = app
            .db
            .restore_tasks()
            .context("Could not read saved tasks for startup recovery")?;
        restored_tasks.sort_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then_with(|| left.created_at.cmp(&right.created_at))
        });
        for mut task in restored_tasks {
            let mut changed = false;
            if task.download_dir.is_none() {
                task.download_dir = Some(app.config.download_dir.clone());
                changed = true;
            }
            if task.options.filename_template == "%(title)s [%(id)s].%(ext)s" {
                task.options.filename_template = "%(title)s.%(ext)s".into();
                changed = true;
            }
            if changed {
                app.db
                    .save_task(&task)
                    .with_context(|| format!("Could not migrate saved task {}", task.id))?;
            }
            if task.is_pending() {
                task.requeue();
                app.save_task(&task)
                    .with_context(|| format!("Could not reset interrupted task {}", task.id))?;
                app.schedule(&task.id)
                    .with_context(|| format!("Could not resume interrupted task {}", task.id))?;
            }
        }
        Ok(app)
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
    pub(crate) fn emit(&self, kind: &str, data: Value) {
        let mut history = self.event_history.lock().unwrap();
        let _ = self.events.send(history.push(kind, data));
    }
    pub(crate) fn tool(&self, name: &str) -> Result<PathBuf> {
        tools::resolve(self, name)
    }
    pub(crate) async fn task_tool(&self, task: &Task, name: &str) -> Result<PathBuf> {
        let path = task
            .tools
            .get(name)
            .with_context(|| format!("Task has no frozen {name} runtime"))?
            .clone();
        let app = self
            .myself
            .get()
            .and_then(Weak::upgrade)
            .context("Application is closed")?;
        let name = name.to_string();
        // Hash every byte before use without occupying a Tokio runtime worker.
        tokio::task::spawn_blocking(move || {
            ensure!(
                path.is_file(),
                "Frozen {name} runtime is missing; restore its saved tool version before retrying"
            );
            tools::validate_frozen(&app, &path, &name)?;
            Ok(path)
        })
        .await
        .context("Runtime verification worker stopped")?
    }
    async fn freeze_tools(&self) -> Result<HashMap<String, PathBuf>> {
        let _guard = tokio::select! {
            guard=self.tool_update_lock.lock()=>guard,
            _=self.shutdown_token.cancelled()=>bail!("Runtime snapshot interrupted"),
        };
        let app = self
            .myself
            .get()
            .and_then(Weak::upgrade)
            .context("Application is closed")?;
        tokio::task::spawn_blocking(move || tools::freeze(&app))
            .await
            .context("Runtime snapshot worker stopped")?
    }
    pub(crate) fn save_task(&self, task: &Task) -> Result<()> {
        let mut history = self.event_history.lock().unwrap();
        let saved = self.db.save_runner_update(task)?;
        let _ = self.events.send(history.push("task.upsert", saved));
        Ok(())
    }
    pub(crate) fn set_stage(
        &self,
        id: &str,
        status: &str,
        stage: &str,
        percent: Option<f64>,
    ) -> Result<()> {
        let mut task = self.db.task(id)?;
        task.stage(status, stage, percent);
        self.save_task(&task)
    }
    pub(crate) fn credential_snapshot(
        &self,
        options: &DownloadOptions,
        url: &str,
    ) -> Result<Option<String>> {
        match options.cookie_id.as_str() {
            "" => Ok(None),
            "auto" => self.credentials.matching(url),
            id => Ok(Some(self.credentials.get(id)?)),
        }
    }

    fn clear_download_secrets(&self, id: &str) -> Result<()> {
        self.credentials
            .delete_secret(&format!("task-cookie:{id}"))?;
        self.credentials.delete_secret(&format!("task-proxy:{id}"))
    }

    fn save_download_secrets(
        &self,
        id: &str,
        cookies: Option<&str>,
        proxy: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let save = |name, value| -> Result<String> {
            let key = format!("task-{name}:{id}");
            self.credentials.put_secret(&key, value)?;
            Ok(key)
        };
        let cookie = cookies.map(|value| save("cookie", value)).transpose()?;
        let proxy = (!proxy.is_empty())
            .then(|| save("proxy", proxy))
            .transpose()?;
        Ok((cookie, proxy))
    }

    pub(crate) fn task_cookies(&self, task: &Task) -> Result<Option<String>> {
        task.cookie_snapshot
            .as_deref()
            .map(|key| {
                self.credentials
                    .secret(key)?
                    .context("Frozen cookie snapshot is missing")
            })
            .transpose()
    }
    pub(crate) fn runtime_options(&self, task: &Task) -> Result<DownloadOptions> {
        let mut options = task.options.clone();
        if let Some(key) = &task.proxy_snapshot {
            options.proxy = self
                .credentials
                .secret(key)?
                .context("Frozen proxy snapshot is missing")?;
        }
        Ok(options)
    }
    fn probe_query(&self, args: &Value) -> Result<ProbeQuery<'_>> {
        let token = self.shutdown_token.child_token();
        let id = match args.get("requestId") {
            Some(value) => {
                let id = value.as_str().context("requestId must be a string")?;
                ensure!(!id.is_empty() && id.len() <= 128, "Invalid requestId");
                let mut queries = self.request_queries.lock().unwrap();
                ensure!(
                    queries.active.len() < 64,
                    "Too many active metadata requests"
                );
                ensure!(
                    !queries.active.contains_key(id),
                    "Metadata requestId is already active"
                );
                if let Some(index) = queries
                    .cancelled_batches
                    .iter()
                    .position(|cancelled| cancelled == id)
                {
                    queries.cancelled_batches.remove(index);
                    token.cancel();
                }
                queries.active.insert(id.into(), token.clone());
                Some(id.into())
            }
            None => None,
        };
        Ok(ProbeQuery {
            app: self,
            id,
            token,
        })
    }
    pub(crate) async fn task_permit(
        &self,
        id: &str,
        slot: &'static str,
        semaphore: &Arc<Semaphore>,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::OwnedSemaphorePermit> {
        self.task_permit_many(id, slot, semaphore, 1, cancel).await
    }
    async fn task_permit_many(
        &self,
        id: &str,
        slot: &'static str,
        semaphore: &Arc<Semaphore>,
        count: u32,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::OwnedSemaphorePermit> {
        let changed = Arc::new(Notify::new());
        let ticket = {
            let mut queues = self.queued_slots.lock().unwrap();
            let priority = self.db.task(id)?.priority;
            let ticket = self.runner_generation.fetch_add(1, Ordering::Relaxed);
            update_slot(queues.entry(slot).or_default(), |queue| {
                let waiter = SlotWaiter {
                    id: id.into(),
                    priority,
                    ticket,
                    changed: changed.clone(),
                };
                let index = queue.partition_point(|other| other.order() < waiter.order());
                queue.insert(index, waiter);
            });
            ticket
        };
        let mut queued = QueuedSlot {
            app: self,
            slot,
            ticket: Some(ticket),
        };
        loop {
            let first = self.queued_slots.lock().unwrap()[slot]
                .front()
                .map(|waiter| waiter.ticket);
            if first == Some(ticket) {
                let permit = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("Operation interrupted"),
                    _ = changed.notified() => continue,
                    permit = semaphore.clone().acquire_many_owned(count) => permit?,
                };
                let mut queues = self.queued_slots.lock().unwrap();
                let queue = queues.get_mut(slot).unwrap();
                // Priority may have changed while the semaphore was granting the permit.
                if queue.front().is_some_and(|waiter| waiter.ticket == ticket) {
                    update_slot(queue, |queue| {
                        queue.pop_front();
                    });
                    queued.ticket = None;
                    return Ok(permit);
                }
            } else {
                tokio::select! {
                    _ = cancel.cancelled() => bail!("Operation interrupted"),
                    _ = changed.notified() => {},
                }
            }
        }
    }
    pub(crate) fn finish_capture_token(&self, id: &str) -> Result<CancellationToken> {
        self.runners
            .lock()
            .unwrap()
            .get(id)
            .map(|runtime| runtime.finish_capture.clone())
            .context("Live capture is no longer running")
    }
    fn schedule(&self, id: &str) -> Result<()> {
        if self.closing.load(Ordering::Acquire) {
            // The task has been saved and startup will resume it.
            return Ok(());
        }
        let mut runners = self.runners.lock().unwrap();
        if runners.get(id).is_some_and(|r| !r.handle.is_finished()) {
            return Ok(());
        }
        let app = self
            .myself
            .get()
            .and_then(Weak::upgrade)
            .context("Application is closed")?;
        let cancel = self.shutdown_token.child_token();
        let finish_capture = CancellationToken::new();
        let running_cancel = cancel.clone();
        let task_id = id.to_string();
        let generation = self.runner_generation.fetch_add(1, Ordering::Relaxed);
        let handle = tokio::spawn(async move {
            let result = app.run_task(&task_id, &running_cancel).await;
            if let Err(error) = result
                && !running_cancel.is_cancelled()
                && let Ok(mut task) = app.db.task(&task_id)
            {
                task.status = if task.manifest.is_some() {
                    "processing_failed"
                } else {
                    "failed"
                }
                .into();
                task.speed = None;
                task.eta = None;
                let _ = app.log_task(&task_id, "error", &format!("{error:#}"));
                task.error = Some(process::redact(&format!("{error:#}")));
                let _ = app.save_task(&task);
            }
            let mut runners = app.runners.lock().unwrap();
            if runners
                .get(&task_id)
                .is_some_and(|runtime| runtime.generation == generation)
            {
                runners.remove(&task_id);
            }
        });
        runners.insert(
            id.into(),
            Runtime {
                generation,
                cancel,
                finish_capture,
                handle,
            },
        );
        Ok(())
    }
    async fn stop_task(&self, id: &str, status: &str) -> Result<()> {
        let runtime = self.runners.lock().unwrap().remove(id);
        if let Some(runtime) = runtime {
            runtime.cancel.cancel();
            let _ = runtime.handle.await;
        }
        let mut task = self.db.task(id)?;
        if matches!(task.status.as_str(), "completed" | "retained") {
            return Ok(());
        }
        task.status = status.into();
        task.speed = None;
        task.eta = None;
        self.save_task(&task)
    }

    async fn clear_for_redownload(&self, previous: &Task) -> Result<()> {
        self.stop_task(&previous.id, "cancelled").await?;
        processing::prepare_redownload(self, previous).await?;
        remove_task_directory(&self.config.data_dir.join("tasks").join(&previous.id))?;
        if !previous.options.processing_temp_dir.is_empty() {
            remove_task_directory(&processing::workspace(self, previous))?;
        }
        Ok(())
    }

    fn download_options(&self, raw_options: Option<&Value>) -> Result<DownloadOptions> {
        let mut options =
            DownloadOptions::parse_preferences(raw_options.cloned().unwrap_or(Value::Null))?;
        if raw_options.and_then(|value| value.get("proxy")).is_none() {
            options.proxy = self.download_proxy()?;
        }
        Ok(options)
    }

    async fn queue_media_download(
        &self,
        url: String,
        key: &str,
        options: &DownloadOptions,
        frozen_tools: &mut Option<HashMap<String, PathBuf>>,
        admitted_id: Option<&str>,
    ) -> Result<Value> {
        let previous = self.db.download_candidate("media", key)?;
        if let Some(task) = previous
            .as_ref()
            .filter(|task| task.is_reusable_download() || admitted_id == Some(task.id.as_str()))
        {
            return Ok(json!({"id":task.id,"status":task.status,"action":"existing"}));
        }
        // Cache cleanup can run between plans if all tasks using this snapshot have gone away.
        if frozen_tools
            .as_ref()
            .is_none_or(|paths| paths.values().any(|path| !path.is_file()))
        {
            *frozen_tools = Some(self.freeze_tools().await?);
        }
        self.admit_download(
            "media",
            url,
            options.clone(),
            previous,
            frozen_tools.as_ref().unwrap().clone(),
        )
        .await
    }

    async fn admit_download(
        &self,
        kind: &str,
        url: String,
        mut options: DownloadOptions,
        previous: Option<Task>,
        tools: HashMap<String, PathBuf>,
    ) -> Result<Value> {
        let cookies = self.credential_snapshot(&options, &url)?;
        if let Some(task) = &previous {
            self.clear_for_redownload(task).await?;
        }
        let restarting = previous.is_some();
        let (id, output_path, previous_outputs) = match previous {
            Some(task) => {
                let mut outputs = task.previous_outputs;
                if kind == "assets" {
                    if task.status == "completed"
                        && let Some(publication) = task.publication
                    {
                        outputs.push(publication.target);
                        outputs.extend(publication.auxiliary.into_iter().map(|file| file.target));
                    }
                    outputs.sort();
                    outputs.dedup();
                }
                self.clear_download_secrets(&task.id)?;
                (task.id, task.output_path, outputs)
            }
            None => (uuid::Uuid::new_v4().to_string(), None, Vec::new()),
        };
        let (cookie_snapshot, proxy_snapshot) =
            self.save_download_secrets(&id, cookies.as_deref(), &options.proxy)?;
        options.proxy.clear();
        let task = Task {
            kind: kind.into(),
            download_dir: Some(self.download_directory()),
            output_path,
            previous_outputs,
            cookie_snapshot,
            proxy_snapshot,
            ..Task::queued(id, url, options, tools)
        };
        if restarting {
            self.db.save_task(&task)?;
        } else {
            self.db.insert_task(&task)?;
        }
        self.emit("task.upsert", task.public());
        self.schedule(&task.id)?;
        Ok(
            json!({"id":task.id,"status":task.status,"action":if restarting {"restarted"} else {"added"}}),
        )
    }

    async fn add_download_plans(&self, plans: &Value, args: &Value) -> Result<Value> {
        let plans = plans.as_array().context("plans must be an array")?;
        ensure!(
            !plans.is_empty() && plans.len() <= 1000,
            "Add between 1 and 1000 URLs"
        );
        let query = self.probe_query(args)?;
        let mut frozen_tools = None;
        let mut admitted = HashMap::<String, String>::new();
        let (mut results, mut issues) = (vec![], vec![]);
        for plan in plans {
            let adding = tokio::select! {
                biased;
                _ = query.token.cancelled() => break,
                guard = self.task_add_lock.lock() => guard,
            };
            let result = async {
                let url = plan["url"].as_str().context("URL must be text")?;
                validate_url(url)?;
                let options = self.download_options(plan.get("options"))?;
                options.require_selected_format()?;
                ensure!(
                    options.collection_mode != "all",
                    "Expand collections before adding download plans"
                );
                let key = download_key(url)?;
                let result = self
                    .queue_media_download(
                        url.into(),
                        &key,
                        &options,
                        &mut frozen_tools,
                        admitted.get(&key).map(String::as_str),
                    )
                    .await?;
                admitted.insert(key, text(&result, "id").into());
                Ok::<_, anyhow::Error>(result)
            }
            .await;
            match result {
                Ok(result) => results.push(result),
                Err(reason) => issues.push(
                    json!({"url":text(plan,"url"),"error":process::redact(&format!("{reason:#}"))}),
                ),
            }
            drop(adding);
            tokio::task::yield_now().await;
        }
        let ids: Vec<_> = results.iter().map(|result| &result["id"]).collect();
        Ok(
            json!({"ids":ids,"results":results,"issues":issues,"cancelled":query.token.is_cancelled()}),
        )
    }

    async fn delete_task(&self, id: &str, delete_files: bool) -> Result<()> {
        self.stop_task(id, "cancelled").await?;
        processing::prepare_task_deletion(self, id).await?;
        self.clear_download_checkpoint(id)?;
        let _publication = self.publication_lock.lock().await;
        let task = self.db.task(id)?;
        let media = if delete_files {
            self.db.media_for_task(id)?
        } else {
            None
        };
        if delete_files {
            if let Some(media) = &media {
                self.remove_owned(&media.path)?;
                for asset in &media.assets {
                    self.remove_owned(asset)?;
                }
            }
            if task.kind == "assets"
                && let Some(publication) = &task.publication
            {
                self.remove_owned(&publication.target)?;
                for auxiliary in &publication.auxiliary {
                    self.remove_owned(&auxiliary.target)?;
                }
            }
            for path in &task.previous_outputs {
                if !self.db.media()?.iter().any(|media| {
                    media.task_id != id && (media.path == *path || media.assets.contains(path))
                }) {
                    self.remove_owned(path)?;
                }
            }
        }
        if delete_files || self.db.media_for_task(id)?.is_none() {
            let mut directories = vec![self.config.data_dir.join("tasks").join(id)];
            if !task.options.processing_temp_dir.is_empty() {
                directories.push(processing::workspace(self, &task));
            }
            for directory in &mut directories {
                reject_links(directory)?;
                if directory.try_exists()? {
                    *directory = directory.canonicalize()?;
                }
            }
            if !delete_files {
                let mut preserved = task.previous_outputs.clone();
                preserved.extend(task.output_path.iter().cloned());
                if let Some(publication) = &task.publication {
                    preserved.push(publication.target.clone());
                    preserved.extend(publication.auxiliary.iter().map(|file| file.target.clone()));
                }
                for media in self.db.media()? {
                    preserved.push(media.path);
                    preserved.extend(media.assets);
                }
                ensure!(
                    !preserved.iter().any(|file| directories
                        .iter()
                        .any(|directory| file.starts_with(directory))),
                    "A saved output is inside this task's cache; task and files were preserved"
                );
            }
            for directory in directories {
                remove_task_directory(&directory)?;
            }
        }
        self.clear_download_secrets(id)?;
        if delete_files || self.db.media_for_task(id)?.is_none() {
            self.remove_task_log(id)?;
        }
        self.db.remove_task(&task, delete_files)?;
        if let Some(media) = media {
            self.emit("media.remove", json!({"id":media.id}));
        }
        self.emit("task.remove", json!({"id":id}));
        Ok(())
    }
    fn resume(&self, id: &str, retry: bool) -> Result<Value> {
        let task = self.db.task(id)?;
        if retry && task.is_pending() {
            return Ok(task.public());
        }
        ensure!(
            if retry {
                task.is_stopped()
            } else {
                matches!(task.status.as_str(), "paused" | "cancelled")
            },
            "Task cannot be resumed in its current state"
        );
        self.requeue_stopped(task)
    }
    // Keep task_add_lock through the one write that publishes the new plan and stage.
    fn requeue_stopped(&self, mut task: Task) -> Result<Value> {
        task.error = None;
        task.requeue();
        self.save_task(&task)?;
        self.schedule(&task.id)?;
        Ok(task.public())
    }
    async fn retry_current(&self, id: &str, overrides: Option<&Value>) -> Result<Value> {
        let mut task = self.db.task(id)?;
        ensure!(
            task.is_stopped(),
            "Only stopped tasks can use current settings"
        );
        ensure!(
            task.kind == "media" && !task.conversion,
            "Use the original processing plan for local conversions and asset tasks"
        );
        let settings = self.public_settings()?;
        let mut options = DownloadOptions::parse(overrides.cloned().unwrap_or_else(|| {
            settings["downloadOptions"]
                .as_object()
                .map(|v| Value::Object(v.clone()))
                .unwrap_or(json!({}))
        }))?;
        options.proxy = self
            .credentials
            .secret("downloadProxy")?
            .unwrap_or_default();
        let cookies = self.credential_snapshot(&options, &task.url)?;
        let tools = self.freeze_tools().await?;
        self.stop_task(id, "cancelled").await?;
        processing::prepare_redownload(self, &task).await?;
        self.clear_download_checkpoint(id)?;
        task = self.db.task(id)?;
        for key in [&task.cookie_snapshot, &task.proxy_snapshot]
            .into_iter()
            .flatten()
        {
            self.credentials.delete_secret(key)?;
        }
        (task.cookie_snapshot, task.proxy_snapshot) =
            self.save_download_secrets(id, cookies.as_deref(), &options.proxy)?;
        options.proxy.clear();
        task.options = options;
        task.download_dir = Some(self.download_directory());
        task.tools = tools;
        task.manifest = None;
        task.publication = None;
        task.destination = None;
        task.steps.clear();
        task.step_index = None;
        task.completed_at = None;
        task.warnings.clear();
        self.requeue_stopped(task)
    }
    pub async fn command(&self, command: &str, args: Value) -> Result<Value> {
        let _active = CommandGuard::begin(self)?;
        match command {
            "sites.check" => sites::check(self, &args).await,
            "tasks.get" => Ok(self.db.task(required_id(&args)?)?.public()),
            "tasks.logs" => self.task_logs(required_id(&args)?, &args),
            "tasks.destination" => destination::resolve(self, required_id(&args)?, &args).await,
            "storage.status" => storage::status(self),
            "storage.cleanup" => storage::cleanup(self).await,
            "tasks.info" => processing::task_info(self, required_id(&args)?)
                .await
                .map_err(|reason| anyhow::anyhow!(self.research_error(&format!("{reason:#}")))),
            "snapshot" => {
                let include_tools = match args.get("includeTools") {
                    Some(value) => value.as_bool().context("includeTools must be a boolean")?,
                    None => true,
                };
                let mut value = {
                    let history = self.event_history.lock().unwrap();
                    json!({"revision":history.revision,"epoch":history.epoch,"version":env!("CARGO_PKG_VERSION"),"tasks":self.db.tasks()?.iter().map(Task::public).collect::<Vec<_>>(),"media":self.db.media()?.iter().map(model::Media::public).collect::<Vec<_>>(),"settings":self.public_settings()?})
                };
                if include_tools {
                    value["tools"] = tools::check(self).await?;
                }
                Ok(value)
            }
            "state.sync" => {
                let since = args["since"]
                    .as_u64()
                    .context("since must be an unsigned revision")?;
                Ok(self
                    .event_history
                    .lock()
                    .unwrap()
                    .sync_client(since, args.get("epoch")))
            }
            "tasks.add" => {
                if let Some(plans) = args.get("plans") {
                    return self.add_download_plans(plans, &args).await;
                }
                let urls = args["urls"].as_array().context("urls must be an array")?;
                ensure!(
                    !urls.is_empty() && urls.len() <= 1000,
                    "Add between 1 and 1000 URLs"
                );
                let options = self.download_options(args.get("options"))?;
                options.require_selected_format()?;
                let mut frozen_tools = None;
                let mut validated = Vec::new();
                for url in urls {
                    let url = url.as_str().context("URL must be text")?;
                    validate_url(url)?;
                    validated.push(url.to_string());
                }
                if options.collection_mode == "all" {
                    let mut expanded = Vec::new();
                    for url in validated {
                        let cookies = self.credential_snapshot(&options, &url)?;
                        let collection = download::collection(
                            self,
                            &url,
                            &options,
                            cookies.as_deref(),
                            &self.shutdown_token,
                        )
                        .await?;
                        for entry in collection["entries"]
                            .as_array()
                            .context("Collection has no entries")?
                        {
                            let url = text(entry, "url");
                            validate_url(url)?;
                            expanded.push(url.into());
                        }
                    }
                    ensure!(
                        !expanded.is_empty() && expanded.len() <= 10000,
                        "Collection has no matching entries or exceeds 10000 entries"
                    );
                    validated = expanded;
                }
                let _adding = self.task_add_lock.lock().await;
                let mut added = std::collections::HashSet::new();
                let mut results = Vec::new();
                for url in validated {
                    let key = download_key(&url)?;
                    if !added.insert(key.clone()) {
                        continue;
                    }
                    results.push(
                        self.queue_media_download(url, &key, &options, &mut frozen_tools, None)
                            .await?,
                    );
                }
                let ids: Vec<_> = results.iter().map(|result| &result["id"]).collect();
                Ok(if args["report"].as_bool() == Some(true) {
                    json!({"ids":ids,"results":results})
                } else {
                    json!(ids)
                })
            }
            "tasks.pause" | "tasks.cancel" => {
                let _adding = self.task_add_lock.lock().await;
                let id = required_id(&args)?;
                ensure!(
                    self.db.task(id)?.status != "retained",
                    "Task is no longer in the queue"
                );
                self.stop_task(
                    id,
                    if command == "tasks.pause" {
                        "paused"
                    } else {
                        "cancelled"
                    },
                )
                .await?;
                Ok(self.db.task(id)?.public())
            }
            "tasks.resume" | "tasks.retry" => {
                let _adding = self.task_add_lock.lock().await;
                self.resume(required_id(&args)?, command == "tasks.retry")
            }
            "tasks.retryCurrent" => {
                let _adding = self.task_add_lock.lock().await;
                self.retry_current(required_id(&args)?, args.get("options"))
                    .await
            }
            "tasks.prioritize" => {
                let _adding = self.task_add_lock.lock().await;
                let id = required_id(&args)?;
                let mut queues = self.queued_slots.lock().unwrap();
                let mut history = self.event_history.lock().unwrap();
                let mut task = self.db.task(id)?;
                ensure!(
                    matches!(
                        task.status.as_str(),
                        "queued" | "waiting_processing" | "paused"
                    ) || task.stage == "waiting_live",
                    "Only waiting tasks can be prioritized"
                );
                let priority = self.db.next_priority()?;
                task.priority = priority;
                self.db.save_task(&task)?;
                let public = task.public();
                let _ = self
                    .events
                    .send(history.push("task.upsert", public.clone()));
                drop(history);
                for queue in queues
                    .values_mut()
                    .filter(|queue| queue.iter().any(|waiter| waiter.id == id))
                {
                    update_slot(queue, |queue| {
                        for waiter in queue.iter_mut().filter(|waiter| waiter.id == id) {
                            waiter.priority = priority;
                        }
                        queue
                            .make_contiguous()
                            .sort_unstable_by_key(SlotWaiter::order);
                    });
                }
                Ok(public)
            }
            "tasks.finishLive" => {
                let task = self.db.task(required_id(&args)?)?;
                ensure!(
                    task.live && task.status == "downloading",
                    "Only an active live capture can be stopped and saved"
                );
                self.finish_capture_token(&task.id)?.cancel();
                Ok(task.public())
            }
            "tasks.pauseAll" => {
                let _adding = self.task_add_lock.lock().await;
                for id in self.db.task_ids_by_status(Task::PENDING)? {
                    self.stop_task(&id, "paused").await?;
                }
                Ok(json!(true))
            }
            "tasks.resumeAll" => {
                let _adding = self.task_add_lock.lock().await;
                for id in self.db.task_ids_by_status(&["paused"])? {
                    self.resume(&id, false)?;
                }
                Ok(json!(true))
            }
            "tasks.delete" => {
                let _adding = self.task_add_lock.lock().await;
                self.delete_task(
                    required_id(&args)?,
                    args["deleteFiles"].as_bool().unwrap_or(false),
                )
                .await?;
                Ok(json!(true))
            }
            "tasks.deleteBatch" => {
                let ids = args["ids"]
                    .as_array()
                    .context("Task IDs must be an array")?;
                ensure!(
                    !ids.is_empty() && ids.len() <= 1000,
                    "Select 1 to 1000 tasks per batch"
                );
                let delete_files = match args.get("deleteFiles") {
                    Some(value) => value.as_bool().context("deleteFiles must be a boolean")?,
                    None => false,
                };
                let ids = ids
                    .iter()
                    .map(|value| {
                        let id = value.as_str().context("Every task ID must be a string")?;
                        uuid::Uuid::parse_str(id).context("Invalid task ID")?;
                        Ok(id)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let _adding = self.task_add_lock.lock().await;
                let mut seen = std::collections::HashSet::new();
                let mut results = Vec::new();
                let mut deleted = 0;
                for id in ids {
                    if !seen.insert(id) {
                        continue;
                    }
                    match self.delete_task(id, delete_files).await {
                        Ok(()) => {
                            deleted += 1;
                            results.push(json!({"id":id,"ok":true}));
                        }
                        Err(error) => results.push(json!({
                            "id":id,"ok":false,"error":self.research_error(&format!("{error:#}"))
                        })),
                    }
                }
                Ok(json!({"deleted":deleted,"failed":results.len() - deleted,"results":results}))
            }
            "tasks.convert" => {
                if let Some(compression) = args.get("compression") {
                    let query = self.probe_query(&args)?;
                    compression::queue(
                        self,
                        required_id(&args)?,
                        serde_json::from_value(compression.clone())?,
                        &query.token,
                    )
                    .await
                } else if let Some(options) = args.get("options") {
                    processing::queue_conversion_options_with_strategy(
                        self,
                        required_id(&args)?,
                        options,
                        text(&args, "strategy"),
                    )
                    .await
                } else {
                    processing::queue_conversion(self, required_id(&args)?, text(&args, "encoder"))
                        .await
                }
            }
            "tasks.convertPreview" => {
                if let Some(compression) = args.get("compression") {
                    let query = self.probe_query(&args)?;
                    let options = if compression
                        .as_object()
                        .is_some_and(|value| value.is_empty())
                    {
                        None
                    } else {
                        Some(serde_json::from_value::<CompressionOptions>(
                            compression.clone(),
                        )?)
                    };
                    compression::preview(self, required_id(&args)?, options.as_ref(), &query.token)
                        .await
                } else {
                    processing::preview_conversion(
                        self,
                        required_id(&args)?,
                        &args["options"],
                        text(&args, "strategy"),
                    )
                    .await
                }
            }
            "tasks.compressRetryCpu" => compression::retry_cpu(self, required_id(&args)?).await,
            "probe.video" | "probe.collection" => {
                let url = text(&args, "url");
                validate_url(url)?;
                let options = self.download_options(args.get("options"))?;
                let cookies = self.credential_snapshot(&options, url)?;
                let query = self.probe_query(&args)?;
                if command == "probe.video" {
                    download::public_probe(self, url, &options, cookies.as_deref(), &query.token)
                        .await
                } else {
                    download::collection(self, url, &options, cookies.as_deref(), &query.token)
                        .await
                }
            }
            "probe.cancel" => {
                let id = required_id(&args)?;
                let mut queries = self.request_queries.lock().unwrap();
                if let Some(token) = queries.active.get(id) {
                    token.cancel();
                } else if args["pendingBatch"] == true {
                    // A cancel can reach the core while the desktop host is still syncing cookies.
                    ensure!(id.len() <= 128, "Invalid requestId");
                    if !queries
                        .cancelled_batches
                        .iter()
                        .any(|cancelled| cancelled == id)
                    {
                        if queries.cancelled_batches.len() >= 64 {
                            queries.cancelled_batches.pop_front();
                        }
                        queries.cancelled_batches.push_back(id.into());
                    }
                }
                Ok(json!(true))
            }
            "settings.save" => self.save_settings(args["settings"].clone()),
            "settings.preferences" => {
                let _settings = self.settings_lock.lock().unwrap();
                let preferences = args["preferences"]
                    .as_object()
                    .context("preferences must be an object")?;
                ensure!(
                    preferences.len() == 1 && preferences.contains_key("deleteMediaOnTaskDelete"),
                    "Unknown preference"
                );
                ensure!(
                    preferences["deleteMediaOnTaskDelete"].is_boolean(),
                    "deleteMediaOnTaskDelete must be a boolean"
                );
                self.db.save_ui_preferences(&args["preferences"])?;
                let settings = self.public_settings()?;
                self.emit("settings.updated", settings.clone());
                Ok(settings)
            }
            "access.status" => Ok(self.access.status()),
            "access.change_password" => {
                let app = self
                    .myself
                    .get()
                    .and_then(Weak::upgrade)
                    .context("Application is closed")?;
                let current = text(&args, "currentPassword").to_string();
                let new = text(&args, "newPassword").to_string();
                tokio::task::spawn_blocking(move || app.access.change_password(&current, &new))
                    .await?
            }
            "tools.check" => {
                let value = tools::check(self).await?;
                self.emit("tools.updated", value.clone());
                Ok(value)
            }
            "tools.update" => tools::update(self, &args).await,
            "tools.latest" => tools::latest(self, &args).await,
            "app.release_status" => releases::status(self).await,
            "cookies.import" => {
                let value = self
                    .credentials
                    .put(text(&args, "name"), text(&args, "text"))?;
                Ok(value)
            }
            "cookies.list" => self.credentials.list(),
            "cookies.status" => self.cookie_status(args.get("url").and_then(Value::as_str)),
            "ai.models" => cover::models(self, &args).await,
            "cookies.delete" => {
                self.credentials.delete(required_id(&args)?)?;
                Ok(json!(true))
            }
            "cookies.browser" => browser::import_browser(self, &args).await,
            "cover.preview"
            | "cover.export"
            | "cover.generate"
            | "cover.cancel"
            | "cover.release_upload" => cover::command(self, command, args).await,
            "media.availability" => availability::check(self, &args).await,
            "media.list" => Ok(json!(
                self.db
                    .media()?
                    .iter()
                    .map(model::Media::public)
                    .collect::<Vec<_>>()
            )),
            "media.file" => {
                let id = required_id(&args)?;
                let kind = text(&args, "kind");
                if kind == "taskThumbnail" {
                    let task = self.db.task(id)?;
                    let path = task.thumbnail.context("Task thumbnail is not available")?;
                    reject_links(&path)?;
                    let canonical = path.canonicalize()?;
                    let directory = self
                        .config
                        .data_dir
                        .join("tasks")
                        .join(id)
                        .join("preview")
                        .canonicalize()?;
                    ensure!(
                        canonical.starts_with(directory),
                        "Task thumbnail is outside its preview directory"
                    );
                    let mime = tools::mime(&canonical);
                    ensure!(
                        matches!(mime, "image/jpeg" | "image/png" | "image/webp"),
                        "Unsupported task thumbnail type"
                    );
                    let metadata = std::fs::metadata(&canonical)?;
                    ensure!(
                        metadata.is_file() && metadata.len() <= 8 * 1024 * 1024,
                        "Task thumbnail is missing or too large"
                    );
                    return Ok(json!({"path":canonical,"mimeType":mime}));
                }
                let media = self.db.media_by_id(id)?;
                let path = if kind.is_empty() || kind == "media" {
                    media.path
                } else {
                    let assets = if kind == "cover" {
                        media.assets.into_iter().rev().collect::<Vec<_>>()
                    } else {
                        media.assets
                    };
                    assets
                        .into_iter()
                        .find(|p| match kind {
                            "cover" | "originalCover" | "thumbnail" => tools::is_cover(p),
                            "description" => p.extension().is_some_and(|e| e == "txt"),
                            "info" => p.extension().is_some_and(|e| e == "json"),
                            "subtitle" => p.extension().is_some_and(|e| {
                                matches!(e.to_str(), Some("vtt" | "srt" | "ass" | "lrc"))
                            }),
                            "chapter" => matches!(
                                tools::mime(p),
                                "video/mp4" | "video/x-matroska" | "video/webm"
                            ),
                            _ => false,
                        })
                        .context("Requested media asset does not exist")?
                };
                let canonical = self.owned_path(&path)?;
                Ok(json!({"path":canonical,"mimeType":tools::mime(&canonical)}))
            }
            _ => bail!("Unknown command: {command}"),
        }
    }
    pub(crate) fn owned_path(&self, path: &std::path::Path) -> Result<PathBuf> {
        reject_links(path)?;
        let canonical = path.canonicalize()?;
        ensure!(
            self.owns_download_path(&canonical)
                || canonical.starts_with(self.config.data_dir.join("assets")),
            "Media file is outside application-owned storage"
        );
        ensure!(canonical.is_file(), "Media file does not exist");
        Ok(canonical)
    }
    pub fn task_copy_value(&self, id: &str, kind: &str) -> Result<String> {
        let task = self.db.task(id)?;
        match kind {
            "title" => Ok(task.title),
            "source" => Ok(task.url),
            "path" => {
                let media = self
                    .db
                    .media_for_task(id)?
                    .context("Result file is not available")?;
                self.owned_path(&media.path)?;
                Ok(media.path.to_string_lossy().into_owned())
            }
            _ => bail!("Unknown copy action"),
        }
    }
    fn remove_owned(&self, path: &std::path::Path) -> Result<()> {
        if path.exists() {
            std::fs::remove_file(self.owned_path(path)?)?;
        }
        Ok(())
    }
    pub fn download_proxy(&self) -> Result<String> {
        Ok(self
            .credentials
            .secret("downloadProxy")?
            .unwrap_or_default())
    }

    fn public_settings(&self) -> Result<Value> {
        let mut value = self.db.settings()?;
        if let Some(object) = value.as_object_mut() {
            object.entry("ffmpegMode").or_insert(json!("compatibility"));
            object.entry("analysisThreads").or_insert(json!(0));
            object.insert(
                "detectedAnalysisThreads".into(),
                json!(std::thread::available_parallelism().map_or(1, |value| value.get())),
            );
            object.remove("apiKey");
            object.remove("aiApiKey");
            object.remove("proxyPassword");
            object.insert(
                "hasAiApiKey".into(),
                json!(
                    self.credentials
                        .secret("aiApiKey")?
                        .is_some_and(|v| !v.is_empty())
                ),
            );
            object.insert(
                "hasProxy".into(),
                json!(
                    self.credentials
                        .secret("downloadProxy")?
                        .is_some_and(|v| !v.is_empty())
                ),
            );
            if let Some(ai) = object.get_mut("ai").and_then(Value::as_object_mut) {
                ai.remove("apiKey");
            }
            if let Some(options) = object
                .get_mut("downloadOptions")
                .and_then(Value::as_object_mut)
            {
                options.remove("proxy");
                options.insert("cookieId".into(), json!("auto"));
                if options
                    .get("fragmentConcurrent")
                    .and_then(Value::as_u64)
                    .is_some_and(|value| value > 8)
                {
                    options.insert("fragmentConcurrent".into(), json!(8));
                }
            }
        }
        Ok(value)
    }
    pub fn import_login_cookies(&self, name: &str, text: &str) -> Result<Value> {
        let _settings = self.settings_lock.lock().unwrap();
        let mut settings = self.public_settings()?;
        let options = settings
            .as_object_mut()
            .context("Settings must be an object")?
            .entry("downloadOptions")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("Download settings must be an object")?;
        let cookie = self.credentials.put(name, text)?;
        let id = cookie["id"].as_str().context("Missing cookie ID")?;
        options.insert("cookieId".into(), json!("auto"));
        if let Err(reason) = self.db.activate_cookie("auto") {
            let _ = self.credentials.delete(id);
            return Err(reason);
        }
        self.emit("settings.updated", settings.clone());
        Ok(json!({"cookie":cookie,"settings":settings}))
    }

    pub fn read_cookie(&self, id: &str) -> Result<String> {
        self.credentials.get(id)
    }

    pub fn cookie_status(&self, url: Option<&str>) -> Result<Value> {
        let records = self.credentials.list()?;
        let sites: Vec<_> = records.as_array().unwrap().iter().map(|cookie| json!({"domains":cookie["domains"],"count":cookie["count"],"updatedAt":cookie["updatedAt"]})).collect();
        let matching = url
            .map(|url| {
                validate_url(url)?;
                self.credentials
                    .matching(url)
                    .map(|cookie| cookie.is_some())
            })
            .transpose()?;
        Ok(json!({"sites":sites,"hasMatchingCookies":matching}))
    }

    pub fn sync_login_cookies(
        &self,
        profile: &str,
        name: &str,
        text: Option<&str>,
    ) -> Result<Option<Value>> {
        let _settings = self.settings_lock.lock().unwrap();
        let Some((cookie, created)) = self.credentials.sync_browser(profile, name, text)? else {
            return Ok(None);
        };
        if created {
            if let Err(reason) = self.db.activate_cookie("auto") {
                let _ = self
                    .credentials
                    .delete(cookie["id"].as_str().context("Missing cookie ID")?);
                return Err(reason);
            }
            self.emit("settings.updated", self.public_settings()?);
        }
        Ok(Some(
            json!({"cookie":cookie,"settings":self.public_settings()?}),
        ))
    }

    fn save_settings(&self, mut value: Value) -> Result<Value> {
        let _settings = self.settings_lock.lock().unwrap();
        let object = value
            .as_object_mut()
            .context("settings must be an object")?;
        object.remove("detectedAnalysisThreads");
        if let Some(threads) = object.get("analysisThreads") {
            ensure!(
                threads.as_u64().is_some_and(|value| value <= 256),
                "analysisThreads must be an integer between 0 and 256"
            );
        }
        if let Some(options) = object.get("downloadOptions") {
            DownloadOptions::parse_preferences(options.clone())?;
        }
        if let Some(enabled) = object.get("clipboardMonitoring") {
            ensure!(
                enabled.is_boolean(),
                "clipboardMonitoring must be a boolean"
            );
        }
        if let Some(mode) = object.get("ffmpegMode") {
            ensure!(
                matches!(mode.as_str(), Some("compatibility" | "efficiency")),
                "ffmpegMode must be compatibility or efficiency"
            );
        }
        if let Some(format) = object.get("completedTimeFormat") {
            let format = format
                .as_str()
                .context("Completion date format must be text")?;
            ensure!(
                !format.trim().is_empty()
                    && format.len() <= 80
                    && !format.chars().any(char::is_control),
                "Completion date format must contain between 1 and 80 characters without control characters"
            );
        }
        if let Some(options) = object
            .get_mut("downloadOptions")
            .and_then(Value::as_object_mut)
            && let Some(proxy) = options.remove("proxy")
        {
            self.credentials.put_secret(
                "downloadProxy",
                proxy.as_str().context("Proxy must be text")?,
            )?;
        }
        for key in ["apiKey", "aiApiKey", "proxyPassword"] {
            if let Some(secret) = object.remove(key) {
                let secret = secret.as_str().context("Secret must be text")?;
                self.credentials.put_secret(key, secret)?;
            }
        }
        if let Some(ai) = object.get_mut("ai").and_then(Value::as_object_mut)
            && let Some(secret) = ai.remove("apiKey")
        {
            self.credentials
                .put_secret("aiApiKey", secret.as_str().context("AI key must be text")?)?;
        }
        self.db.save_settings(&value)?;
        let public = self.public_settings()?;
        self.emit("settings.updated", public.clone());
        Ok(public)
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.closing.store(true, Ordering::Release);
        self.shutdown_token.cancel();
        loop {
            let notified = self.commands_done.notified();
            if self.active_commands.load(Ordering::Acquire) == 0 {
                break;
            }
            notified.await;
        }
        let runners = std::mem::take(&mut *self.runners.lock().unwrap());
        for (_, runtime) in runners {
            runtime.cancel.cancel();
            let _ = runtime.handle.await;
        }
        for mut task in self
            .db
            .tasks_by_status(&["probing", "downloading", "processing"])?
        {
            task.requeue();
            self.save_task(&task)?;
        }
        self.task_log_writer.finish()?;
        self.db.checkpoint()?;
        Ok(())
    }
}

fn required_id(args: &Value) -> Result<&str> {
    let id = text(args, "id");
    ensure!(!id.is_empty(), "An ID is required");
    Ok(id)
}

fn download_key(value: &str) -> Result<String> {
    let mut url = url::Url::parse(value)?;
    url.set_fragment(None);
    let host = url.host_str().unwrap_or("");
    let video = if matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        url.query_pairs()
            .find(|(key, _)| key == "v")
            .map(|(_, value)| value.into_owned())
            .or_else(|| {
                url.path()
                    .strip_prefix("/shorts/")
                    .or_else(|| url.path().strip_prefix("/live/"))
                    .map(|value| value.trim_end_matches('/').to_string())
            })
    } else if host == "youtu.be" {
        Some(url.path().trim_matches('/').to_string())
    } else {
        None
    };
    if let Some(video) = video.filter(|value| !value.is_empty()) {
        return Ok(format!("youtube:{video}"));
    }
    Ok(url.to_string())
}

fn remove_task_directory(path: &std::path::Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        metadata => {
            ensure!(metadata?.is_dir(), "Task workspace is not a directory");
        }
    }
    reject_links(path)?;
    let parent = path
        .parent()
        .context("Task workspace has no parent")?
        .canonicalize()?;
    let canonical = path.canonicalize()?;
    ensure!(
        canonical.parent() == Some(parent.as_path()),
        "Task workspace resolved outside its parent"
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid task workspace")?;
    let id = name.strip_prefix("HuifaRust-").unwrap_or(name);
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == id,
        "Invalid task workspace ID"
    );
    std::fs::remove_dir_all(canonical)?;
    Ok(())
}

struct CommandGuard<'a>(&'a App);
impl<'a> CommandGuard<'a> {
    fn begin(app: &'a App) -> Result<Self> {
        app.active_commands.fetch_add(1, Ordering::AcqRel);
        let guard = Self(app);
        ensure!(
            !app.closing.load(Ordering::Acquire),
            "Application is shutting down"
        );
        Ok(guard)
    }
}
impl Drop for CommandGuard<'_> {
    fn drop(&mut self) {
        if self.0.active_commands.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.commands_done.notify_waiters();
        }
    }
}

pub fn reject_links(path: &std::path::Path) -> Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if !matches!(component, std::path::Component::Normal(_)) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Cannot validate owned path {}", current.display()));
            }
        };
        #[cfg(target_os = "macos")]
        if meta.file_type().is_symlink()
            && let Some(target) = macos_system_alias(&current, &std::fs::read_link(&current)?)
        {
            // Permit only fixed macOS aliases, then validate all remaining user components.
            reject_links(&target)?;
            current = target;
            continue;
        }
        ensure!(
            !meta.file_type().is_symlink(),
            "Symbolic links cannot be used as owned files"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "Reparse points cannot be used as owned files"
            );
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn macos_system_alias(path: &std::path::Path, link: &std::path::Path) -> Option<PathBuf> {
    let target = if path == std::path::Path::new("/tmp") {
        std::path::Path::new("/private/tmp")
    } else if path == std::path::Path::new("/var") {
        std::path::Path::new("/private/var")
    } else if path == std::path::Path::new("/etc") {
        std::path::Path::new("/private/etc")
    } else {
        return None;
    };
    (path.parent()?.join(link) == target).then(|| target.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn test_config(root: &std::path::Path, output: &str) -> AppConfig {
        AppConfig {
            data_dir: root.join("data"),
            download_dir: root.join(output),
            tool_dir: None,
        }
    }

    pub(crate) fn native_tools() -> PathBuf {
        std::env::var_os("HUIFA_TEST_TOOLS")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runtime-tools")
            })
    }

    pub(crate) fn native_config(root: &std::path::Path, output: &str) -> AppConfig {
        AppConfig {
            tool_dir: Some(native_tools()),
            ..test_config(root, output)
        }
    }

    #[test]
    fn owned_paths_allow_only_exact_macos_system_alias_targets() -> Result<()> {
        use std::path::Path;
        for name in ["tmp", "var", "etc"] {
            let alias = PathBuf::from(format!("/{name}"));
            let target = PathBuf::from(format!("/private/{name}"));
            for link in [target.clone(), PathBuf::from(format!("private/./{name}"))] {
                assert_eq!(macos_system_alias(&alias, &link), Some(target.clone()));
            }
            assert!(macos_system_alias(&alias, Path::new("/Users/example/elsewhere")).is_none());
            assert!(macos_system_alias(&alias.join("user-link"), &target).is_none());
            assert!(macos_system_alias(Path::new("/owned/var"), &target).is_none());
        }
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("regular"))?;
        std::fs::write(root.path().join("regular/file"), b"owned")?;
        reject_links(&root.path().join("regular/file"))?;
        reject_links(&root.path().join("not-created/file"))?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn owned_paths_accept_macos_temp_alias_but_reject_user_symlinks() -> Result<()> {
        use std::{os::unix::fs::symlink, path::Path};
        let root = tempfile::Builder::new()
            .prefix("huifa-owned-")
            .tempdir_in("/tmp")?;
        let directory = root.path().join("regular");
        std::fs::create_dir(&directory)?;
        let file = directory.join("file");
        std::fs::write(&file, b"owned")?;
        reject_links(&file)?;
        reject_links(&root.path().canonicalize()?.join("regular/file"))?;
        reject_links(&root.path().join("not-created/file"))?;
        for name in ["tmp", "var", "etc"] {
            let alias = PathBuf::from(format!("/{name}"));
            assert!(std::fs::symlink_metadata(&alias)?.file_type().is_symlink());
            reject_links(&alias)?;
        }
        let directory_link = root.path().join("directory-link");
        symlink(&directory, &directory_link)?;
        assert!(reject_links(&directory_link.join("file")).is_err());
        assert!(reject_links(&directory_link.join("not-created/file")).is_err());
        let file_link = root.path().join("file-link");
        symlink(&file, &file_link)?;
        assert!(reject_links(&file_link).is_err());
        let broken_link = root.path().join("broken-link");
        symlink(Path::new("missing"), &broken_link)?;
        assert!(reject_links(&broken_link).is_err());
        assert_eq!(std::fs::read(&file)?, b"owned");
        Ok(())
    }

    #[tokio::test]
    async fn startup_errors_identify_the_failed_stage_and_preserve_existing_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let data_dir = root.path().join("data");
        std::fs::write(&data_dir, b"existing user data")?;
        let error = App::open(AppConfig {
            data_dir: data_dir.clone(),
            download_dir: root.path().join("downloads"),
            tool_dir: None,
        })
        .await
        .err()
        .context("A data file cannot be used as the application folder")?;
        let message = format!("{error:#}");
        assert!(message.contains("Could not create the application data folder"));
        assert!(message.contains(data_dir.to_string_lossy().as_ref()));
        assert!(error.chain().count() >= 2);
        assert_eq!(std::fs::read(&data_dir)?, b"existing user data");
        Ok(())
    }

    #[tokio::test]
    async fn ffmpeg_mode_defaults_to_compatibility_and_persists_only_valid_choices() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "output");
        let app = App::open(config.clone()).await?;
        assert_eq!(app.public_settings()?["ffmpegMode"], "compatibility");
        app.command(
            "settings.save",
            json!({"settings":{"ffmpegMode":"efficiency"}}),
        )
        .await?;
        for mode in [json!(null), json!(true), json!("latest"), json!([])] {
            assert!(
                app.command("settings.save", json!({"settings":{"ffmpegMode":mode}}))
                    .await
                    .is_err()
            );
            assert_eq!(app.public_settings()?["ffmpegMode"], "efficiency");
        }
        app.shutdown().await?;
        drop(app);
        let app = App::open(config).await?;
        assert_eq!(app.public_settings()?["ffmpegMode"], "efficiency");
        app.command(
            "settings.save",
            json!({"settings":{"ffmpegMode":"compatibility"}}),
        )
        .await?;
        assert_eq!(app.public_settings()?["ffmpegMode"], "compatibility");
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn analysis_threads_settings_default_validate_persist_and_ignore_client_detection()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "output");
        let app = App::open(config.clone()).await?;
        let detected = std::thread::available_parallelism().map_or(1, |value| value.get());
        assert_eq!(app.public_settings()?["analysisThreads"], 0);
        assert_eq!(app.public_settings()?["detectedAnalysisThreads"], detected);
        app.command(
            "settings.save",
            json!({"settings":{"analysisThreads":4,"detectedAnalysisThreads":999999}}),
        )
        .await?;
        assert_eq!(app.public_settings()?["analysisThreads"], 4);
        assert_eq!(app.public_settings()?["detectedAnalysisThreads"], detected);
        assert!(app.db.settings()?.get("detectedAnalysisThreads").is_none());
        for value in [json!(0.5), json!(-1), json!(257), json!("4"), json!(null)] {
            assert!(
                app.command(
                    "settings.save",
                    json!({"settings":{"analysisThreads":value,"detectedAnalysisThreads":0}})
                )
                .await
                .is_err()
            );
            assert_eq!(app.public_settings()?["analysisThreads"], 4);
            assert!(app.db.settings()?.get("detectedAnalysisThreads").is_none());
        }
        app.shutdown().await?;
        drop(app);
        let app = App::open(config).await?;
        assert_eq!(app.public_settings()?["analysisThreads"], 4);
        assert_eq!(app.public_settings()?["detectedAnalysisThreads"], detected);
        app.command("settings.save", json!({"settings":{"analysisThreads":256}}))
            .await?;
        assert_eq!(app.public_settings()?["analysisThreads"], 256);
        app.command("settings.save", json!({"settings":{"analysisThreads":0}}))
            .await?;
        assert_eq!(app.public_settings()?["analysisThreads"], 0);
        app.command(
            "settings.save",
            json!({"settings":{"uiLanguage":"en-US","detectedAnalysisThreads":1}}),
        )
        .await?;
        assert_eq!(app.public_settings()?["analysisThreads"], 0);
        assert_eq!(app.public_settings()?["detectedAnalysisThreads"], detected);
        assert!(app.db.settings()?.get("detectedAnalysisThreads").is_none());
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn clipboard_monitoring_is_opt_in_validated_and_persistent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "output");
        let app = App::open(config.clone()).await?;
        assert_ne!(app.public_settings()?["clipboardMonitoring"], true);
        let saved = app
            .command(
                "settings.save",
                json!({"settings":{"clipboardMonitoring":true}}),
            )
            .await?;
        assert_eq!(saved["clipboardMonitoring"], true);
        for value in [json!(null), json!("true"), json!(1), json!([])] {
            assert!(
                app.command(
                    "settings.save",
                    json!({"settings":{"clipboardMonitoring":value}})
                )
                .await
                .is_err()
            );
            assert_eq!(app.public_settings()?["clipboardMonitoring"], true);
        }
        app.shutdown().await?;
        drop(app);
        let app = App::open(config).await?;
        assert_eq!(app.public_settings()?["clipboardMonitoring"], true);
        app.command(
            "settings.save",
            json!({"settings":{"clipboardMonitoring":false}}),
        )
        .await?;
        assert_eq!(app.public_settings()?["clipboardMonitoring"], false);
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn quick_snapshot_reads_saved_state_without_executing_runtime_tools() -> Result<()> {
        let root = tempfile::tempdir()?;
        let tools = root.path().join("tools");
        std::fs::create_dir(&tools)?;
        for name in ["yt-dlp", "ffmpeg", "ffprobe", "qjs"] {
            std::fs::write(
                tools.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                b"not an executable",
            )?;
        }
        let app = App::open(AppConfig {
            data_dir: root.path().join("data"),
            download_dir: root.path().join("downloads"),
            tool_dir: Some(tools),
        })
        .await?;
        let task = paused_task(Default::default());
        app.db.insert_task(&task)?;
        app.command("settings.save", json!({"settings":{"uiLanguage":"zh-CN"}}))
            .await?;
        let quick = app
            .command("snapshot", json!({"includeTools":false}))
            .await?;
        assert_eq!(quick["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(quick["tasks"][0]["id"], task.id);
        assert_eq!(quick["settings"]["uiLanguage"], "zh-CN");
        assert!(quick["media"].is_array());
        assert!(quick.get("tools").is_none());
        let full = app.command("snapshot", json!({})).await?;
        assert_eq!(full["tools"].as_array().unwrap().len(), 4);
        assert!(
            full["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["available"] == false)
        );
        assert_eq!(
            app.command("snapshot", json!({"includeTools":true}))
                .await?["tools"],
            full["tools"]
        );
        for value in [json!(null), json!("false"), json!(0), json!([])] {
            assert!(
                app.command("snapshot", json!({"includeTools":value}))
                    .await
                    .is_err()
            );
        }
        app.shutdown().await?;
        Ok(())
    }
    #[tokio::test]
    async fn saved_media_info_errors_hide_storage_paths_and_preserve_task_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "downloads")).await?;
        let mut task = paused_task(Default::default());
        task.stage("completed", "completed", Some(100.0));
        task.size = Some(123);
        task.output_path = Some(app.config.download_dir.join("missing.mp4"));
        app.db.insert_task(&task)?;
        let error = app
            .command("tasks.info", json!({"id":task.id}))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            !error.contains(&app.config.download_dir.to_string_lossy().to_string()),
            "{error}"
        );
        assert_eq!(app.db.task(&task.id)?.size, Some(123));
        assert_eq!(app.db.task(&task.id)?.status, "completed");
        assert!(
            app.command("tasks.info", json!({"path":"/unowned/file"}))
                .await
                .is_err()
        );
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn saved_cookie_view_reads_only_the_requested_identity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let text = "# Netscape HTTP Cookie File\n#HttpOnly_.example.com\tTRUE\t/\tTRUE\t0\tSID\tprivate-value\n";
        let saved = app.import_login_cookies("Saved login", text)?;
        let id = saved["cookie"]["id"].as_str().unwrap();
        let before = app.public_settings()?;
        assert_eq!(app.read_cookie(id)?, text);
        assert_eq!(app.public_settings()?, before);
        assert!(
            !app.command("cookies.list", json!({}))
                .await?
                .to_string()
                .contains("private-value")
        );
        assert!(app.command("cookies.read", json!({"id":id})).await.is_err());
        assert!(app.read_cookie("../.credentials.key").is_err());
        assert!(app.read_cookie("secret-aiApiKey").is_err());
        app.command("cookies.delete", json!({"id":id})).await?;
        assert!(app.read_cookie(id).is_err());
        app.shutdown().await?;
        Ok(())
    }

    #[test]
    fn workspace_cleanup_rejects_other_names() -> Result<()> {
        let root = tempfile::tempdir()?;
        let keep = root.path().join("keep");
        std::fs::create_dir(&keep)?;
        std::fs::write(keep.join("keep.txt"), b"unrelated")?;
        assert!(remove_task_directory(&keep).is_err());
        assert!(keep.join("keep.txt").is_file());
        #[cfg(unix)]
        {
            let link = root.path().join(uuid::Uuid::new_v4().to_string());
            std::os::unix::fs::symlink(&keep, &link)?;
            assert!(remove_task_directory(&link).is_err());
            assert!(keep.join("keep.txt").is_file());
        }
        Ok(())
    }

    #[tokio::test]
    async fn independent_mcp_and_ui_saves_do_not_replay_stale_settings() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        app.mcp_save_settings(json!({"enabled":false,"autoStart":false,"port":19492}))?;
        let mut stale = app.db.settings()?;
        app.mcp_save_settings(json!({"enabled":true,"autoStart":true,"port":20492}))?;
        stale["uiLanguage"] = json!("en-US");
        app.db.save_settings(&stale)?;
        assert_eq!(app.mcp_settings()?["port"], 20492);
        let mut events = app.subscribe();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| -> Result<()> {
            let app = &app;
            let mcp_start = barrier.clone();
            let mcp = scope.spawn(move || -> Result<()> {
                mcp_start.wait();
                for port in 21000..21032 {
                    app.mcp_save_settings(json!({"enabled":true,"autoStart":true,"port":port}))?;
                }
                Ok(())
            });
            barrier.wait();
            for index in 0..32 {
                app.save_settings(json!({"uiLanguage":"en-US","appearanceTheme":"light",
                    "downloadOptions":{"fragmentConcurrent":6},"saveIndex":index,
                    "mcp":{"enabled":false,"autoStart":false,"port":19492}}))?;
            }
            mcp.join().expect("MCP save thread panicked")?;
            Ok(())
        })?;
        let saved = app.public_settings()?;
        assert_eq!(saved["mcp"]["port"], 21031);
        assert_eq!(saved["mcp"]["autoStart"], true);
        assert_eq!(saved["saveIndex"], 31);
        assert_eq!(saved["downloadOptions"]["fragmentConcurrent"], 6);
        let latest_settings_event = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| event.kind == "settings.updated")
            .last()
            .context("Concurrent settings writes emitted no update")?;
        assert_eq!(latest_settings_event.data, saved);
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn ui_preferences_persist_without_overwriting_settings_or_accepting_stale_drafts()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "output");
        let app = App::open(config.clone()).await?;
        let draft = json!({"uiLanguage":"en-US","appearanceTheme":"light","completedTimeFormat":"YYMMDD HH:mm","downloadOptions":{"fragmentConcurrent":6}});
        app.command("settings.save", json!({"settings":draft}))
            .await?;
        let saved = app
            .command(
                "settings.preferences",
                json!({"preferences":{"deleteMediaOnTaskDelete":true}}),
            )
            .await?;
        assert_eq!(saved["uiPreferences"]["deleteMediaOnTaskDelete"], true);
        assert_eq!(saved["uiLanguage"], "en-US");
        assert_eq!(saved["downloadOptions"]["fragmentConcurrent"], 6);
        let mut stale = draft;
        stale["appearanceTheme"] = json!("dark");
        stale["uiPreferences"] = json!({"deleteMediaOnTaskDelete":false});
        let saved = app
            .command("settings.save", json!({"settings":stale}))
            .await?;
        assert_eq!(saved["appearanceTheme"], "dark");
        assert_eq!(saved["uiPreferences"]["deleteMediaOnTaskDelete"], true);
        app.mcp_save_settings(json!({"enabled":false,"autoStart":true,"port":19492}))?;
        app.shutdown().await?;
        drop(app);
        let app = App::open(config).await?;
        let saved = app.public_settings()?;
        assert_eq!(saved["uiPreferences"]["deleteMediaOnTaskDelete"], true);
        assert_eq!(saved["appearanceTheme"], "dark");
        assert_eq!(saved["downloadOptions"]["fragmentConcurrent"], 6);
        assert_eq!(saved["mcp"]["autoStart"], true);
        assert_eq!(saved["completedTimeFormat"], "YYMMDD HH:mm");
        for format in [json!(""), json!("YY\nMM"), json!("Y".repeat(81)), json!(42)] {
            assert!(
                app.command(
                    "settings.save",
                    json!({"settings":{"completedTimeFormat":format}})
                )
                .await
                .is_err()
            );
        }
        assert_eq!(
            app.public_settings()?["completedTimeFormat"],
            "YYMMDD HH:mm"
        );
        app.command(
            "settings.preferences",
            json!({"preferences":{"deleteMediaOnTaskDelete":false}}),
        )
        .await?;
        assert_eq!(
            app.public_settings()?["uiPreferences"]["deleteMediaOnTaskDelete"],
            false
        );
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn ui_preferences_reject_unknown_fields_and_non_boolean_values() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let previous = app.public_settings()?;
        for preferences in [
            json!(null),
            json!([]),
            json!({}),
            json!({"deleteMediaOnTaskDelete":"true"}),
            json!({"deleteMediaOnTaskDelete":1}),
            json!({"unknown":true}),
            json!({"deleteMediaOnTaskDelete":true,"unknown":false}),
        ] {
            assert!(
                app.command("settings.preferences", json!({"preferences":preferences}))
                    .await
                    .is_err()
            );
            assert_eq!(app.public_settings()?, previous);
        }
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn saved_configuration_and_secrets_survive_reopening() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "output");
        let app = App::open(config.clone()).await?;
        let options = DownloadOptions {
            quality: "1080p".into(),
            container: "mp4".into(),
            fragment_concurrent: 6,
            subtitle_language: "en".into(),
            organize_task_folder: true,
            proxy: "http://fixture-user:fixture-password@proxy.example.test:8080".into(),
            ..Default::default()
        };
        app.command(
            "settings.save",
            json!({"settings":{
                "downloadOptions":options,"uiLanguage":"en-US","appearanceTheme":"light",
                "desktopNotifications":true,"aiBaseUrl":"https://models.example.test/v1",
                "aiModel":"fixture-image","aiApiKey":"fixture-api-key"
            }}),
        )
        .await?;
        app.mcp_save_settings(json!({"enabled":false,"autoStart":true,"port":20492}))?;
        let cookies =
            "# Netscape HTTP Cookie File\n.example.test\tTRUE\t/\tTRUE\t0\tSID\tfixture-session\n";
        app.sync_login_cookies("embedded", "Browser", Some(cookies))?;
        let saved = app.public_settings()?;
        app.shutdown().await?;
        drop(app);
        let app = App::open(config).await?;
        assert_eq!(app.public_settings()?, saved);
        assert_eq!(saved["hasAiApiKey"], true);
        assert_eq!(saved["hasProxy"], true);
        assert!(!saved.to_string().contains("fixture-api-key"));
        assert!(!saved.to_string().contains("fixture-password"));
        assert_eq!(
            app.credentials.secret("aiApiKey")?.as_deref(),
            Some("fixture-api-key")
        );
        assert_eq!(app.download_proxy()?, options.proxy);
        assert_eq!(
            app.credentials
                .matching("https://www.example.test/media")?
                .as_deref(),
            Some(cookies)
        );
        let mut stored = DownloadOptions::parse(saved["downloadOptions"].clone())?;
        stored.proxy = options.proxy.clone();
        assert_eq!(
            serde_json::to_value(stored)?,
            serde_json::to_value(options)?
        );
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn audit_processing_folder_survives_settings_round_trip() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let folder = root.path().join("processing");
        let saved = app
            .command(
                "settings.save",
                json!({"settings":{"downloadOptions":{"processingTempDir":folder}}}),
            )
            .await?;
        assert_eq!(saved["downloadOptions"]["processingTempDir"], json!(folder));
        app.shutdown().await?;
        drop(app);
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let options = DownloadOptions::parse(app.public_settings()?["downloadOptions"].clone())?;
        assert_eq!(PathBuf::from(options.processing_temp_dir), folder);
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn audit_task_deletion_cleans_only_its_files_and_secrets_and_emits_media_removal()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let processing = root.path().join("custom");
        std::fs::create_dir_all(&processing)?;
        let sentinel = processing.join("keep.txt");
        std::fs::write(&sentinel, b"unrelated")?;
        for delete_files in [false, true] {
            let mut task = paused_task(HashMap::new());
            task.options.processing_temp_dir = processing.to_string_lossy().into();
            task.proxy_snapshot = Some(format!("task-proxy:{}", task.id));
            // A saved source manifest has already cleared the cookie reference.
            app.credentials
                .put_secret(&format!("task-cookie:{}", task.id), "cookie snapshot")?;
            app.credentials
                .put_secret(task.proxy_snapshot.as_ref().unwrap(), "proxy snapshot")?;
            app.credentials.put_secret("aiApiKey", "keep this key")?;
            app.db.insert_task(&task)?;
            let source = app.config.data_dir.join("tasks").join(&task.id);
            let workspace = processing.join(format!("HuifaRust-{}", task.id));
            std::fs::create_dir_all(&source)?;
            std::fs::create_dir_all(&workspace)?;
            std::fs::write(source.join("source.bin"), b"source")?;
            std::fs::write(workspace.join("prepared.bin"), b"working media")?;
            let checkpoint = source.join("sources/download-checkpoint.json");
            std::fs::create_dir_all(checkpoint.parent().unwrap())?;
            std::fs::write(&checkpoint, b"private extraction metadata")?;
            let path = app.config.download_dir.join(format!("{}.mp4", task.id));
            std::fs::write(&path, b"output")?;
            let media = model::Media {
                media_info: None,
                id: uuid::Uuid::new_v4().to_string(),
                task_id: task.id.clone(),
                title: "Audit".into(),
                filename: "output.mp4".into(),
                size: 6,
                duration: 1.0,
                path: path.clone(),
                assets: vec![],
            };
            app.db.complete(&task, &media)?;
            let mut events = app.subscribe();
            app.command(
                "tasks.delete",
                json!({"id":task.id,"deleteFiles":delete_files}),
            )
            .await?;
            assert!(
                app.credentials
                    .secret(&format!("task-cookie:{}", task.id))?
                    .is_none()
            );
            assert!(
                app.credentials
                    .secret(task.proxy_snapshot.as_ref().unwrap())?
                    .is_none()
            );
            assert_eq!(
                app.credentials.secret("aiApiKey")?.as_deref(),
                Some("keep this key")
            );
            assert_eq!(path.exists(), !delete_files);
            assert_eq!(source.exists(), !delete_files);
            assert_eq!(workspace.exists(), !delete_files);
            assert!(!checkpoint.exists());
            assert_eq!(app.db.media_for_task(&task.id)?.is_none(), delete_files);
            if delete_files {
                assert!(app.db.task(&task.id).is_err());
            } else {
                assert_eq!(app.db.task(&task.id)?.status, "retained");
                assert!(app.db.tasks()?.iter().all(|item| item.id != task.id));
                assert!(
                    app.research_tasks()?
                        .iter()
                        .all(|item| item["id"] != task.id)
                );
            }
            let mut removed = false;
            while let Ok(event) = events.try_recv() {
                if event.kind == "media.remove" {
                    assert_eq!(event.data["id"], media.id);
                    removed = true;
                }
            }
            assert_eq!(removed, delete_files);
            assert!(sentinel.is_file());
        }
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn deleting_unfinished_records_cleans_caches_but_preserves_saved_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let processing = root.path().join("custom");
        std::fs::create_dir_all(&processing)?;
        let sentinel = processing.join("keep.txt");
        std::fs::write(&sentinel, b"unrelated")?;
        for status in ["paused", "failed", "cancelled"] {
            for custom_workspace in [false, true] {
                let mut task = paused_task(HashMap::new());
                task.status = status.into();
                if custom_workspace {
                    task.options.processing_temp_dir = processing.to_string_lossy().into();
                }
                let output = app.download_directory().join(format!("{}.mp4", task.id));
                std::fs::write(&output, b"saved media")?;
                task.output_path = Some(output.clone());
                let sources = app.config.data_dir.join("tasks").join(&task.id);
                let workspace = processing::workspace(&app, &task);
                std::fs::create_dir_all(sources.join("sources"))?;
                std::fs::create_dir_all(&workspace)?;
                std::fs::write(sources.join("sources/video.part"), b"partial media")?;
                std::fs::write(workspace.join("intermediate.mp4"), b"intermediate media")?;
                app.db.insert_task(&task)?;
                app.command("tasks.delete", json!({"id":task.id,"deleteFiles":false}))
                    .await?;
                assert!(app.db.task(&task.id).is_err());
                assert!(
                    !sources.exists(),
                    "deleted task left unreachable source files"
                );
                assert!(
                    !workspace.exists(),
                    "deleted task left unreachable processing files"
                );
                assert_eq!(std::fs::read(&output)?, b"saved media");
                assert_eq!(std::fs::read(&sentinel)?, b"unrelated");
            }
        }
        for custom_workspace in [false, true] {
            let mut nested = paused_task(HashMap::new());
            if custom_workspace {
                nested.options.processing_temp_dir = processing.to_string_lossy().into();
            }
            let directory = processing::workspace(&app, &nested);
            std::fs::create_dir_all(&directory)?;
            let output = directory.join("saved.mp4");
            std::fs::write(&output, b"saved inside old workspace")?;
            nested.output_path = Some(output.canonicalize()?);
            app.db.insert_task(&nested)?;
            assert!(
                app.command("tasks.delete", json!({"id":nested.id,"deleteFiles":false}))
                    .await
                    .is_err()
            );
            assert!(app.db.task(&nested.id).is_ok());
            assert_eq!(std::fs::read(output)?, b"saved inside old workspace");
        }
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn batch_deletion_validates_the_complete_request_before_removing_tasks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let task = paused_task(HashMap::new());
        app.db.insert_task(&task)?;
        for args in [
            json!({"ids":[]}),
            json!({"ids":[task.id,7]}),
            json!({"ids":[task.id,"../outside"]}),
            json!({"ids":[task.id],"deleteFiles":"true"}),
            json!({"ids":vec![task.id.clone();1001]}),
        ] {
            assert!(app.command("tasks.deleteBatch", args).await.is_err());
            assert_eq!(app.db.task(&task.id)?.status, "paused");
        }
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn batch_deletion_stops_work_deduplicates_and_reports_partial_results() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        for delete_files in [false, true] {
            let mut active = paused_task(HashMap::new());
            active.status = "downloading".into();
            app.db.insert_task(&active)?;
            let stopped = Arc::new(AtomicBool::new(false));
            let did_stop = stopped.clone();
            let cancel = CancellationToken::new();
            let running_cancel = cancel.clone();
            let handle = tokio::spawn(async move {
                running_cancel.cancelled().await;
                did_stop.store(true, Ordering::Release);
            });
            app.runners.lock().unwrap().insert(
                active.id.clone(),
                Runtime {
                    generation: 0,
                    cancel,
                    finish_capture: CancellationToken::new(),
                    handle,
                },
            );

            let mut completed = paused_task(HashMap::new());
            completed.stage("completed", "completed", Some(100.0));
            app.db.insert_task(&completed)?;
            let path = app
                .config
                .download_dir
                .join(format!("{}.mp4", completed.id));
            let asset = path.with_extension("srt");
            std::fs::write(&path, b"video")?;
            std::fs::write(&asset, b"subtitle")?;
            let media = model::Media {
                id: uuid::Uuid::new_v4().to_string(),
                task_id: completed.id.clone(),
                title: completed.title.clone(),
                filename: "output.mp4".into(),
                size: 5,
                duration: 1.0,
                path: path.clone(),
                assets: vec![asset.clone()],
                media_info: None,
            };
            app.db.complete(&completed, &media)?;
            let mut blocked = paused_task(HashMap::new());
            let outside = root.path().join(format!("{}.txt", blocked.id));
            std::fs::write(&outside, b"unrelated")?;
            blocked.previous_outputs.push(outside.clone());
            app.db.insert_task(&blocked)?;
            let missing = uuid::Uuid::new_v4().to_string();
            let report = app
                .command(
                    "tasks.deleteBatch",
                    json!({
                        "ids":[active.id,missing,completed.id,active.id,blocked.id],
                        "deleteFiles":delete_files
                    }),
                )
                .await?;
            assert_eq!(report["results"].as_array().unwrap().len(), 4);
            assert_eq!(report["deleted"], if delete_files { 2 } else { 3 });
            assert_eq!(report["failed"], if delete_files { 2 } else { 1 });
            assert_eq!(report["results"][0], json!({"id":active.id,"ok":true}));
            assert_eq!(report["results"][1]["id"], missing);
            assert_eq!(report["results"][1]["ok"], false);
            assert_eq!(report["results"][2], json!({"id":completed.id,"ok":true}));
            assert!(stopped.load(Ordering::Acquire));
            assert!(app.db.task(&active.id).is_err());
            assert_eq!(path.exists(), !delete_files);
            assert_eq!(asset.exists(), !delete_files);
            assert_eq!(
                app.db.media_for_task(&completed.id)?.is_none(),
                delete_files
            );
            if delete_files {
                assert!(app.db.task(&completed.id).is_err());
                assert_eq!(report["results"][3]["ok"], false);
                assert!(app.db.task(&blocked.id).is_ok());
            } else {
                assert_eq!(app.db.task(&completed.id)?.status, "retained");
                assert!(app.db.task(&blocked.id).is_err());
            }
            assert_eq!(std::fs::read(&outside)?, b"unrelated");
            assert!(
                !report
                    .to_string()
                    .contains(root.path().to_string_lossy().as_ref())
            );
        }
        app.shutdown().await?;
        Ok(())
    }

    pub(super) fn paused_task(tools: HashMap<String, PathBuf>) -> Task {
        Task {
            title: "Frozen runtime".into(),
            status: "paused".into(),
            ..Task::queued(
                uuid::Uuid::new_v4().to_string(),
                "https://example.test/frozen.mp4".into(),
                DownloadOptions::default(),
                tools,
            )
        }
    }

    #[tokio::test]
    async fn retry_publishes_one_complete_transition_before_the_runner_starts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(test_config(root.path(), "downloads")).await?;
        for status in ["failed", "processing_failed", "paused", "cancelled"] {
            for ready in [false, true] {
                for command in ["tasks.retry", "tasks.compressRetryCpu", "tasks.resume"] {
                    let mut task = paused_task(Default::default());
                    task.status = status.into();
                    task.priority = 17;
                    task.error = Some("old error".into());
                    task.options.encoder = "hevc_nvenc".into();
                    task.compression = Some(model::CompressionOptions {
                        encoder: task.options.encoder.clone(),
                        ..Default::default()
                    });
                    task.manifest = ready.then(|| model::SourceManifest {
                        version: 1,
                        directory: root.path().to_owned(),
                        files: vec![],
                        metadata: Value::Null,
                        duration: None,
                        chapters: vec![],
                        sponsor_segments: vec![],
                        output_extension: "mp4".into(),
                    });
                    app.db.insert_task(&task)?;
                    let mut events = app.events.subscribe();
                    let result = app.command(command, json!({"id":task.id})).await;
                    let saved = app.db.task(&task.id)?;
                    if command == "tasks.resume" && status.ends_with("failed") {
                        assert!(result.is_err());
                        assert!(events.is_empty());
                        assert_eq!(saved.public(), task.public());
                        continue;
                    }
                    let expected = if ready {
                        "waiting_processing"
                    } else {
                        "queued"
                    };
                    let encoder = if command == "tasks.compressRetryCpu" {
                        "libx265"
                    } else {
                        "hevc_nvenc"
                    };
                    assert_eq!(saved.status, expected);
                    assert_eq!(saved.stage, expected);
                    assert_eq!(saved.priority, 17);
                    assert!(saved.error.is_none());
                    assert_eq!(saved.options.encoder, encoder);
                    assert_eq!(saved.compression.as_ref().unwrap().encoder, encoder);
                    let reply = result?;
                    assert_eq!(reply, saved.public());
                    // The current-thread runtime cannot poll a new runner until we yield.
                    let event = events.try_recv()?;
                    assert_eq!(event.kind, "task.upsert");
                    assert_eq!(event.data, reply, "{status} {command} ready={ready}");
                    assert!(events.is_empty());
                }
            }
        }
        app.shutdown().await
    }

    #[tokio::test]
    async fn deleting_old_task_waits_for_publication_and_preserves_replacement() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "downloads")).await?;
        let target = app.download_directory().join("same.mp4");
        std::fs::write(&target, b"original")?;
        let mut old = paused_task(Default::default());
        old.stage("completed", "completed", Some(100.0));
        old.output_path = Some(target.clone());
        app.db.insert_task(&old)?;
        let media = model::Media {
            id: "original-media".into(),
            task_id: old.id.clone(),
            title: old.title.clone(),
            filename: "same.mp4".into(),
            size: 8,
            duration: 1.0,
            path: target.clone(),
            assets: vec![],
            media_info: None,
        };
        app.db.complete(&old, &media)?;
        let mut next = paused_task(Default::default());
        next.stage("completed", "completed", Some(100.0));
        next.output_path = Some(target.clone());
        next.destination = Some(destination::Destination {
            target: target.clone(),
            confirmed: true,
            occupied: vec![destination::Occupied {
                path: target.clone(),
                hash: Some(download::hash_file(&target)?.0),
                size: 8,
                owners: vec![old.id.clone()],
            }],
        });
        app.db.insert_task(&next)?;
        let gate = app.publication_lock.lock().await;
        let deleting = app.delete_task(&old.id, true);
        tokio::pin!(deleting);
        assert!(futures_util::poll!(&mut deleting).is_pending());
        let replacing = async {
            let _publication = app.publication_lock.lock().await;
            assert!(app.db.task(&old.id).is_ok());
            std::fs::write(&target, b"replacement")?;
            app.db.complete(
                &next,
                &model::Media {
                    id: "replacement-media".into(),
                    task_id: next.id.clone(),
                    size: 11,
                    ..media.clone()
                },
            )?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::pin!(replacing);
        assert!(futures_util::poll!(&mut replacing).is_pending());
        drop(gate);
        let (deleted, replaced) = tokio::join!(deleting, replacing);
        deleted?;
        replaced?;
        assert!(app.db.task(&old.id).is_err());
        assert!(app.db.media_for_task(&next.id)?.is_some());
        assert_eq!(std::fs::read(&target)?, b"replacement");
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn removed_queue_item_keeps_library_conversion_and_redownload_working() -> Result<()> {
        let root = tempfile::tempdir()?;
        let bundled = root.path().join("tools");
        std::fs::create_dir_all(&bundled)?;
        for name in ["yt-dlp", "ffmpeg", "ffprobe", "qjs"] {
            std::fs::write(
                bundled.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                format!("fixture {name}"),
            )?;
        }
        let app = App::open(AppConfig {
            data_dir: root.path().join("data"),
            download_dir: root.path().join("downloads"),
            tool_dir: Some(bundled),
        })
        .await?;
        let network = app.metadata.acquire_many(3).await?;
        let processor = app.processor.acquire_many(2).await?;
        let mut task = paused_task(app.freeze_tools().await?);
        task.stage("completed", "completed", Some(100.0));
        let path = app.config.download_dir.join("original.mp4");
        std::fs::write(&path, b"original media")?;
        let obsolete = app.config.download_dir.join("obsolete.mkv");
        std::fs::write(&obsolete, b"pending cleanup")?;
        task.previous_outputs = vec![obsolete.clone()];
        task.output_path = Some(path.clone());
        app.db.insert_task(&task)?;
        app.db.complete(
            &task,
            &model::Media {
                media_info: None,
                id: "retained-media".into(),
                task_id: task.id.clone(),
                title: task.title.clone(),
                filename: "original.mp4".into(),
                size: 14,
                duration: 1.0,
                path: path.clone(),
                assets: vec![],
            },
        )?;
        app.command("tasks.delete", json!({"id":task.id,"deleteFiles":false}))
            .await?;
        assert_eq!(app.db.task(&task.id)?.status, "retained");
        assert!(app.db.tasks()?.is_empty());
        let conversion = app
            .research_convert_media_options("retained-media", &json!({"container":"mkv"}))
            .await?;
        let conversion_id = conversion["id"].as_str().unwrap();
        assert_ne!(conversion_id, task.id);
        assert_eq!(
            app.db.task(conversion_id)?.manifest.unwrap().files[0].path,
            path
        );
        app.command(
            "tasks.delete",
            json!({"id":conversion_id,"deleteFiles":true}),
        )
        .await?;
        let added = app
            .command("tasks.add", json!({"urls":[task.url],"report":true}))
            .await?;
        assert_eq!(added["ids"][0], task.id);
        assert_eq!(added["results"][0]["action"], "restarted");
        assert_eq!(
            app.db.task(&task.id)?.previous_outputs,
            vec![obsolete.clone()]
        );
        assert_eq!(std::fs::read(&path)?, b"original media");
        app.command("tasks.delete", json!({"id":task.id,"deleteFiles":false}))
            .await?;
        assert_eq!(app.db.task(&task.id)?.status, "retained");
        app.command("tasks.delete", json!({"id":task.id,"deleteFiles":true}))
            .await?;
        assert!(app.db.task(&task.id).is_err());
        assert!(app.db.media_for_task(&task.id)?.is_none());
        assert!(!path.exists());
        assert!(!obsolete.exists());
        drop(processor);
        drop(network);
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_adds_reuse_active_and_paused_tasks_and_restart_completed_record()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let bundled = root.path().join("tools");
        std::fs::create_dir_all(&bundled)?;
        for name in ["yt-dlp", "ffmpeg", "ffprobe", "qjs"] {
            std::fs::write(
                bundled.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                format!("fixture {name}"),
            )?;
        }
        let app = App::open(AppConfig {
            data_dir: root.path().join("data"),
            download_dir: root.path().join("downloads"),
            tool_dir: Some(bundled),
        })
        .await?;
        let permit = app.metadata.acquire_many(3).await?;
        let request = json!({"urls":["https://www.youtube.com/watch?v=abcdef12345&list=one","https://youtu.be/abcdef12345"],"options":{"quality":"best"},"report":true});
        let (one, two) = tokio::join!(
            app.command("tasks.add", request.clone()),
            app.command("tasks.add", request.clone())
        );
        let one = one?;
        let two = two?;
        let id = one["ids"][0].as_str().unwrap();
        assert_eq!(one["ids"], two["ids"]);
        assert_eq!(one["ids"].as_array().unwrap().len(), 1);
        assert_eq!(two["results"][0]["action"], "existing");
        assert_eq!(app.db.tasks()?.len(), 1);
        app.stop_task(id, "paused").await?;
        let paused=app.command("tasks.add",json!({"urls":["https://youtu.be/abcdef12345"],"options":{"quality":"worst"},"report":true})).await?;
        assert_eq!(paused["results"][0]["status"], "paused");
        assert_eq!(app.db.task(id)?.options.quality, "best");
        let result_path = app.config.download_dir.join("旧标题 [abcdef12345].mkv");
        std::fs::write(&result_path, b"old valid media")?;
        let mut task = app.db.task(id)?;
        task.stage("completed", "completed", Some(100.0));
        assert!(task.completed_at.is_some());
        task.output_path = Some(result_path.clone());
        app.db.save_task(&task)?;
        let restarted=app.command("tasks.add",json!({"urls":["https://youtu.be/abcdef12345"],"options":{"quality":"worst"},"report":true})).await?;
        assert_eq!(restarted["ids"][0], id);
        assert_eq!(restarted["results"][0]["action"], "restarted");
        assert_eq!(app.db.task(id)?.options.quality, "worst");
        assert!(app.db.task(id)?.completed_at.is_none());
        assert_eq!(app.db.tasks()?.len(), 1);
        app.stop_task(id, "cancelled").await?;
        assert_eq!(std::fs::read(result_path)?, b"old valid media");
        assert_ne!(
            download_key("https://example.test/play?id=one&token=a")?,
            download_key("https://example.test/play?id=two&token=a")?
        );
        assert_eq!(
            download_key("https://example.test/play?id=one#fragment")?,
            download_key("https://example.test/play?id=one")?
        );
        drop(permit);
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cluster_of_concurrent_aliases_has_one_new_task_and_one_frozen_plan() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = test_config(root.path(), "downloads");
        let tool_dir = root.path().join("tools");
        std::fs::create_dir(&tool_dir)?;
        for name in ["yt-dlp", "ffmpeg", "ffprobe"] {
            std::fs::write(
                tool_dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                name,
            )?;
        }
        config.tool_dir = Some(tool_dir);
        let app = App::open(config).await?;
        let _metadata = app.metadata.clone().acquire_many_owned(3).await?;
        for index in 0..8 {
            let video = format!("video{index:06}");
            let urls = [
                format!("https://youtu.be/{video}"),
                format!("https://www.youtube.com/watch?v={video}&list=sample"),
                format!("https://m.youtube.com/shorts/{video}/"),
            ];
            let aliases = urls.iter().cycle().skip(index % 3).take(urls.len());
            let replies =
                futures_util::future::join_all(aliases.zip(["best", "worst", "720p"]).map(
                    |(url, quality)| {
                        app.command(
                            "tasks.add",
                            json!({"urls":[url],"options":{"quality":quality},"report":true}),
                        )
                    },
                ))
                .await
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
            let winner = replies
                .iter()
                .position(|value| value["results"][0]["action"] == "added")
                .context("No request queued a task")?;
            let id = replies[winner]["ids"][0].as_str().unwrap();
            for (position, report) in replies.iter().enumerate() {
                assert_eq!(report["ids"], json!([id]));
                assert_eq!(
                    report["results"][0]["action"],
                    if position == winner {
                        "added"
                    } else {
                        "existing"
                    }
                );
            }
            let public = app.command("tasks.get", json!({"id":id})).await?;
            assert_eq!(
                public["options"]["quality"],
                ["best", "worst", "720p"][winner]
            );
        }
        assert_eq!(
            app.command("snapshot", json!({"includeTools":false}))
                .await?["tasks"]
                .as_array()
                .unwrap()
                .len(),
            8
        );
        app.shutdown().await
    }

    #[tokio::test]
    async fn legacy_default_filename_migrates_without_renaming_files_or_custom_templates()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "downloads");
        let app = App::open(config.clone()).await?;
        app.db.save_settings(&json!({"downloadOptions":{"filenameTemplate":"%(title)s [%(id)s].%(ext)s","quality":"720p"},"uiLanguage":"en-US"}))?;
        let mut task = paused_task(Default::default());
        task.options.filename_template = "%(title)s [%(id)s].%(ext)s".into();
        let old_path = app
            .config
            .download_dir
            .join("Original title [source-id].mp4");
        std::fs::write(&old_path, b"existing video")?;
        task.output_path = Some(old_path.clone());
        app.db.insert_task(&task)?;
        let mut expected = vec![(task.id.clone(), "%(title)s.%(ext)s".to_owned())];
        for prefix in ["", "custom-", "原标题 ", "%(id)s-", " ["] {
            for template in [
                "%(title)s.%(ext)s",
                "%(id)s.%(ext)s",
                "%(title)s [%(id)s].%(ext)s",
            ] {
                let template = format!("{prefix}{template}");
                if template == task.options.filename_template {
                    continue;
                }
                let mut custom = paused_task(Default::default());
                custom.options.filename_template = template.clone();
                app.db.insert_task(&custom)?;
                expected.push((custom.id, template));
            }
        }
        app.shutdown().await?;
        drop(app);
        for _ in 0..2 {
            let app = App::open(config.clone()).await?;
            let settings = app.db.settings()?;
            assert_eq!(
                settings["downloadOptions"]["filenameTemplate"],
                "%(title)s.%(ext)s"
            );
            assert_eq!(settings["downloadOptions"]["quality"], "720p");
            assert_eq!(settings["uiLanguage"], "en-US");
            for (id, template) in &expected {
                assert_eq!(&app.db.task(id)?.options.filename_template, template);
            }
            assert_eq!(app.db.task(&task.id)?.output_path.as_ref(), Some(&old_path));
            assert_eq!(std::fs::read(&old_path)?, b"existing video");
            app.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn task_copy_preserves_original_source_and_complete_unicode_result_path() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "downloads")).await?;
        let mut task = paused_task(Default::default());
        task.title = "【视频】中文标题".into();
        task.url = "https://example.test/play?id=42&signature=private".into();
        app.db.insert_task(&task)?;
        assert_eq!(app.task_copy_value(&task.id, "title")?, task.title);
        assert_eq!(app.task_copy_value(&task.id, "source")?, task.url);
        assert!(app.task_copy_value(&task.id, "path").is_err());
        let path = app
            .config
            .download_dir
            .join("中文目录/【视频】中文标题 [42].mkv");
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, b"saved result")?;
        let media = model::Media {
            media_info: None,
            id: uuid::Uuid::new_v4().to_string(),
            task_id: task.id.clone(),
            title: task.title.clone(),
            filename: path.file_name().unwrap().to_string_lossy().into(),
            size: 12,
            duration: 1.0,
            path: path.clone(),
            assets: vec![],
        };
        app.db.complete(&task, &media)?;
        assert_eq!(
            app.task_copy_value(&task.id, "path")?,
            path.to_string_lossy()
        );
        assert!(!task.public().to_string().contains("signature"));
        std::fs::remove_file(path)?;
        assert!(app.task_copy_value(&task.id, "path").is_err());
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn task_preview_is_available_before_media_and_confined_to_its_task() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "downloads")).await?;
        let mut task = paused_task(HashMap::new());
        let mut legacy = serde_json::to_value(&task)?;
        legacy.as_object_mut().unwrap().remove("thumbnail");
        assert!(serde_json::from_value::<Task>(legacy)?.thumbnail.is_none());
        let path = app
            .config
            .data_dir
            .join("tasks")
            .join(&task.id)
            .join("preview/thumbnail.jpg");
        std::fs::create_dir_all(path.parent().unwrap())?;
        image::RgbImage::from_pixel(2, 2, image::Rgb([40, 60, 80])).save(&path)?;
        task.thumbnail = Some(path.clone());
        app.db.insert_task(&task)?;
        assert!(app.db.media_for_task(&task.id)?.is_none());
        assert_eq!(task.public()["hasThumbnail"], true);
        assert!(task.public().get("thumbnail").is_none());
        let value = app
            .command("media.file", json!({"id":task.id,"kind":"taskThumbnail"}))
            .await?;
        assert_eq!(
            PathBuf::from(value["path"].as_str().unwrap()),
            path.canonicalize()?
        );
        assert_eq!(value["mimeType"], "image/jpeg");
        for wrong in [
            app.config.download_dir.join("other.jpg"),
            app.config
                .data_dir
                .join("tasks/other/preview/thumbnail.jpg"),
            path.with_file_name("secret.txt"),
        ] {
            std::fs::create_dir_all(wrong.parent().unwrap())?;
            std::fs::write(&wrong, b"private")?;
            task.thumbnail = Some(wrong);
            app.db.save_task(&task)?;
            assert!(
                app.command("media.file", json!({"id":task.id,"kind":"taskThumbnail"}))
                    .await
                    .is_err()
            );
        }
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn frozen_tools_survive_source_upgrade_and_restart_and_reject_tampering() -> Result<()> {
        let root = tempfile::tempdir()?;
        let bundled = root.path().join("bundled");
        std::fs::create_dir_all(&bundled)?;
        let names = ["yt-dlp", "ffmpeg", "ffprobe", "deno"];
        let source = |name: &str| bundled.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        for name in names {
            std::fs::write(source(name), format!("{name}:version-one"))?;
        }
        let config = AppConfig {
            data_dir: root.path().join("data"),
            download_dir: root.path().join("downloads"),
            tool_dir: Some(bundled.clone()),
        };
        let app = App::open(config.clone()).await?;
        let old = paused_task(app.freeze_tools().await?);
        ensure!(
            old.tools["ffmpeg"].parent() == old.tools["ffprobe"].parent(),
            "FFmpeg and FFprobe were frozen into different directories"
        );
        app.db.insert_task(&old)?;
        ensure!(
            old.public().get("tools").is_none(),
            "Runtime paths reached the public task snapshot"
        );
        app.shutdown().await?;
        drop(app);

        for name in names {
            std::fs::write(source(name), format!("{name}:version-two"))?;
        }
        let app = App::open(config.clone()).await?;
        let saved = app.db.task(&old.id)?;
        let new = paused_task(app.freeze_tools().await?);
        app.db.insert_task(&new)?;
        for name in names {
            let old_path = app.task_tool(&saved, name).await?;
            let new_path = app.task_tool(&new, name).await?;
            ensure!(
                old_path == old.tools[name] && old_path != new_path,
                "Upgrade changed a frozen runtime or failed to adopt a new runtime"
            );
            ensure!(
                std::fs::read(&old_path)? == format!("{name}:version-one").as_bytes(),
                "An old task switched runtime bytes"
            );
            ensure!(
                std::fs::read(&new_path)? == format!("{name}:version-two").as_bytes(),
                "A new task did not adopt the upgraded runtime"
            );
        }
        app.shutdown().await?;
        drop(app);

        let app = App::open(config).await?;
        let saved = app.db.task(&old.id)?;
        let new = app.db.task(&new.id)?;
        for name in names {
            ensure!(
                app.task_tool(&saved, name).await? == old.tools[name]
                    && app.task_tool(&new, name).await? == new.tools[name],
                "Restart lost a runtime snapshot"
            );
        }
        for name in names {
            let mut unsafe_task = saved.clone();
            unsafe_task.tools.insert(name.into(), source(name));
            ensure!(
                app.task_tool(&unsafe_task, name).await.is_err(),
                "A mutable runtime path was accepted for {name}"
            );
            let cached = &saved.tools[name];
            #[cfg(windows)]
            #[allow(clippy::permissions_set_readonly_false)]
            {
                let mut permissions = std::fs::metadata(cached)?.permissions();
                permissions.set_readonly(false);
                std::fs::set_permissions(cached, permissions)?;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(cached, std::fs::Permissions::from_mode(0o700))?;
            }
            let original = std::fs::metadata(cached)?;
            std::fs::write(cached, vec![b'X'; original.len() as usize])?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(cached)?
                .set_times(std::fs::FileTimes::new().set_modified(original.modified()?))?;
            ensure!(
                app.task_tool(&saved, name).await.is_err(),
                "Changed {name} bytes with the same size and modification time were accepted"
            );
            assert_eq!(app.task_tool(&new, name).await?, new.tools[name]);
            std::fs::write(cached, format!("{name}:version-one"))?;
            assert_eq!(app.task_tool(&saved, name).await?, old.tools[name]);
        }

        let missing = paused_task(HashMap::new());
        app.db.insert_task(&missing)?;
        app.command("tasks.resume", json!({"id":missing.id}))
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let task = app.db.task(&missing.id)?;
                if task.status == "failed" {
                    ensure!(
                        task.tools.is_empty()
                            && task
                                .error
                                .as_deref()
                                .is_some_and(|e| e.contains("frozen yt-dlp")),
                        "A missing snapshot was silently replaced"
                    );
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await??;
        app.shutdown().await?;
        Ok(())
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn queue_errors_do_not_leave_waiting_entries() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let slots = Arc::new(Semaphore::new(0));
        let cancel = CancellationToken::new();
        assert!(
            app.task_permit("missing", "test", &slots, &cancel)
                .await
                .is_err()
        );
        assert!(app.queued_slots.lock().unwrap().is_empty());
        let task = tests::paused_task(Default::default());
        app.db.insert_task(&task)?;
        cancel.cancel();
        assert!(
            app.task_permit(&task.id, "test", &slots, &cancel)
                .await
                .is_err()
        );
        assert!(app.queued_slots.lock().unwrap()["test"].is_empty());
        slots.close();
        assert!(
            app.task_permit(&task.id, "test", &slots, &CancellationToken::new())
                .await
                .is_err()
        );
        assert!(app.queued_slots.lock().unwrap()["test"].is_empty());
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_wakeups_do_not_read_tasks_and_keep_fifo() -> Result<()> {
        let mut wake_read_counts = Vec::new();
        let counts: &[_] = match std::env::var("HUIFA_PERF").as_deref() {
            Ok("5000") => &[5000; 3],
            Ok("1") => &[2000; 5],
            _ => &[25, 50, 100],
        };
        for &count in counts {
            let root = tempfile::tempdir()?;
            let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
            let slots = Arc::new(Semaphore::new(0));
            let (sender, mut receiver) = tokio::sync::mpsc::channel(count);
            let mut ids = Vec::new();
            let mut handles = Vec::new();
            let mut cancellations = Vec::new();
            for _ in 0..count {
                let task = tests::paused_task(Default::default());
                app.db.insert_task(&task)?;
                ids.push(task.id.clone());
                let cancel = CancellationToken::new();
                cancellations.push(cancel.clone());
                let (runner, slots, sender, id) =
                    (app.clone(), slots.clone(), sender.clone(), task.id);
                handles.push(tokio::spawn(async move {
                    if let Ok(permit) = runner.task_permit(&id, "test", &slots, &cancel).await {
                        let _ = sender.send((id, permit)).await;
                    }
                }));
                tokio::time::timeout(Duration::from_secs(2), async {
                    while app
                        .queued_slots
                        .lock()
                        .unwrap()
                        .get("test")
                        .map_or(0, VecDeque::len)
                        != ids.len()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
            }
            app.command("tasks.prioritize", json!({"id":ids[count - 1]}))
                .await?;
            let mut progress_task = tests::paused_task(Default::default());
            progress_task.status = "downloading".into();
            app.db.insert_task(&progress_task)?;
            let reads = app.db.task_read_count();
            let start = std::time::Instant::now();
            let progress_app = app.clone();
            let progress_writer = tokio::task::spawn_blocking(move || -> Result<Vec<f64>> {
                let mut latencies = Vec::new();
                for percent in 1..=20 {
                    progress_task.progress = f64::from(percent);
                    let start = std::time::Instant::now();
                    progress_app.save_task(&progress_task)?;
                    latencies.push(start.elapsed().as_secs_f64() * 1000.0);
                }
                Ok(latencies)
            });
            cancellations[0].cancel();
            tokio::time::timeout(Duration::from_secs(2), async {
                while app
                    .queued_slots
                    .lock()
                    .unwrap()
                    .get("test")
                    .map_or(0, VecDeque::len)
                    != count - 1
                {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            slots.add_permits(1);
            for expected in std::iter::once(&ids[count - 1]).chain(ids[1..count - 1].iter()) {
                let (id, permit) = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                    .await?
                    .context("No queued task started")?;
                assert_eq!(&id, expected);
                drop(permit);
            }
            for handle in handles {
                handle.await?;
            }
            let drain_ms = start.elapsed().as_secs_f64() * 1000.0;
            let mut progress_ms = progress_writer.await??;
            progress_ms.sort_by(f64::total_cmp);
            let wake_reads = app.db.task_read_count() - reads;
            println!(
                "queue_waiters={count} wake_task_reads={wake_reads} drain_ms={drain_ms:.3} concurrent_progress_p95_ms={:.3}",
                progress_ms[18]
            );
            wake_read_counts.push(wake_reads);
            assert!(app.queued_slots.lock().unwrap()["test"].is_empty());
            app.shutdown().await?;
        }
        assert_eq!(
            wake_read_counts,
            vec![0; counts.len()],
            "queue comparisons must not query task records"
        );
        Ok(())
    }

    #[tokio::test]
    async fn promotions_follow_the_visible_unsigned_maximum_without_loading_history() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let app = App::open(tests::test_config(root.path(), "downloads")).await?;
        let target = tests::paused_task(Default::default());
        app.db.insert_task(&target)?;
        let mut other = tests::paused_task(Default::default());
        other.priority = u64::MAX;
        other.status = "retained".into();
        app.db.insert_task(&other)?;
        for priority in [0, 255, 65_535, i64::MAX as u64, u64::MAX - 1] {
            let mut task = tests::paused_task(Default::default());
            task.priority = priority;
            app.db.insert_task(&task)?;
            let reads = app.db.task_read_count();
            let result = app
                .command("tasks.prioritize", json!({"id":target.id}))
                .await?;
            assert_eq!(result["priority"], priority + 1);
            assert_eq!(
                app.db.task_read_count() - reads,
                1,
                "only the promoted task is needed"
            );
            app.db.remove_task(&task, true)?;
        }
        assert!(
            app.command("tasks.prioritize", json!({"id":target.id}))
                .await
                .is_err()
        );
        assert_eq!(app.db.task(&target.id)?.priority, u64::MAX);
        app.db.remove_task(&target, true)?;
        other.status = "paused".into();
        other.priority = 0;
        app.db.save_task(&other)?;
        assert_eq!(
            app.command("tasks.prioritize", json!({"id":other.id}))
                .await?["priority"],
            1
        );
        app.shutdown().await
    }

    #[tokio::test]
    async fn queue_admission_respects_fifo_after_any_promotion_and_cancellation() -> Result<()> {
        use futures_util::{StreamExt, stream::FuturesUnordered};

        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let tasks = [0, 0, 2, 1].map(|priority| {
            let mut task = tests::paused_task(Default::default());
            task.priority = priority;
            task
        });
        for task in &tasks {
            app.db.insert_task(task)?;
        }
        for promoted in 0..tasks.len() {
            for cancelled in 0..=tasks.len() {
                let slots = Arc::new(Semaphore::new(0));
                let cancellations = tasks.each_ref().map(|_| CancellationToken::new());
                let mut waiting = FuturesUnordered::new();
                for (index, (task, cancel)) in tasks.iter().zip(cancellations.iter()).enumerate() {
                    app.db.save_task(task)?;
                    let (app, slots) = (&app, &slots);
                    waiting.push(async move {
                        (
                            index,
                            app.task_permit(&task.id, "test", slots, cancel).await,
                        )
                    });
                    assert!(futures_util::poll!(waiting.next()).is_pending());
                }
                app.command("tasks.prioritize", json!({"id":tasks[promoted].id}))
                    .await?;
                if let Some(cancel) = cancellations.get(cancelled) {
                    cancel.cancel();
                    let (index, result) =
                        tokio::time::timeout(Duration::from_secs(2), waiting.next())
                            .await?
                            .context("No cancelled task returned")?;
                    assert_eq!(index, cancelled);
                    assert!(result.is_err());
                }
                slots.add_permits(1);
                for expected in std::iter::once(promoted)
                    .chain([2, 3, 0, 1].into_iter().filter(|index| *index != promoted))
                    .filter(|index| *index != cancelled)
                {
                    let (index, permit) =
                        tokio::time::timeout(Duration::from_secs(2), waiting.next())
                            .await?
                            .context("No queued task returned")?;
                    assert_eq!(
                        index, expected,
                        "promoted={promoted}, cancelled={cancelled}"
                    );
                    let permit = permit?;
                    assert_eq!(slots.available_permits(), 0);
                    drop(permit);
                }
                assert!(waiting.is_empty());
                assert_eq!(slots.available_permits(), 1);
            }
        }
        app.shutdown().await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prioritizing_preserves_sources_saved_while_waiting_for_the_queue() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(tests::test_config(root.path(), "output")).await?;
        let mut task = tests::paused_task(Default::default());
        task.stage("queued", "queued", None);
        app.db.insert_task(&task)?;
        app.db
            .insert_task(&tests::paused_task(Default::default()))?;
        let promote = {
            let _queues = app.queued_slots.lock().unwrap();
            let promote = tokio::spawn({
                let app = app.clone();
                let args = json!({"id":task.id});
                async move { app.command("tasks.prioritize", args).await }
            });
            let start = std::time::Instant::now();
            while app.task_add_lock.try_lock().is_ok() {
                ensure!(
                    start.elapsed() < Duration::from_secs(5),
                    "Prioritization did not acquire the admission lock"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            task.manifest = Some(model::SourceManifest {
                version: 1,
                directory: root.path().into(),
                files: vec![],
                metadata: json!({"id":"saved-source"}),
                duration: None,
                chapters: vec![],
                sponsor_segments: vec![],
                output_extension: "mp4".into(),
            });
            task.stage("waiting_processing", "waiting_processing", None);
            app.save_task(&task)?;
            promote
        };
        assert_eq!(promote.await??["status"], "waiting_processing");
        let saved = app.db.task(&task.id)?;
        assert_eq!(saved.priority, 1);
        assert_eq!(
            saved
                .manifest
                .context("Saved source manifest was lost")?
                .metadata["id"],
            "saved-source"
        );
        app.shutdown().await
    }

    #[tokio::test]
    async fn a_late_runner_save_cannot_undo_a_promotion_or_publish_stale_priority() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(tests::test_config(root.path(), "output")).await?;
        let mut changes = app.subscribe();
        for status in ["queued", "waiting_processing", "paused"] {
            let mut stale = tests::paused_task(Default::default());
            stale.stage(status, status, None);
            app.db.insert_task(&stale)?;
            for stage in ["probing", "downloading", "processing"] {
                let promoted = app
                    .command("tasks.prioritize", json!({"id":stale.id}))
                    .await?;
                assert_eq!(changes.try_recv()?.data, promoted);
                stale.stage(stage, stage, None);
                app.save_task(&stale)?;
                let saved = app.db.task(&stale.id)?;
                assert_eq!(saved.status, stage);
                assert_eq!(saved.priority, promoted["priority"].as_u64().unwrap());
                assert_eq!(changes.try_recv()?.data, saved.public());
                assert_eq!(app.db.next_priority()?, saved.priority + 1);
                stale.stage(status, status, None);
                app.save_task(&stale)?;
                assert_eq!(changes.try_recv()?.data["priority"], promoted["priority"]);
            }
        }
        app.shutdown().await
    }

    #[tokio::test]
    async fn retry_is_idempotent_while_queued_or_running() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let _blocked = app.metadata.clone().acquire_many_owned(3).await?;
        let mut task = tests::paused_task(Default::default());
        task.status = "failed".into();
        task.error = Some("Connection reset by peer".into());
        app.db.insert_task(&task)?;
        let queued = app.command("tasks.retry", json!({"id":task.id})).await?;
        assert_eq!(queued["status"], "queued");
        assert!(queued["error"].is_null());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if app
                    .queued_slots
                    .lock()
                    .unwrap()
                    .get("metadata")
                    .is_some_and(|queue| queue.iter().any(|waiter| waiter.id == task.id))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let runner = app.runners.lock().unwrap()[&task.id].handle.id();
        for status in [
            "queued",
            "probing",
            "downloading",
            "waiting_processing",
            "processing",
        ] {
            let mut current = app.db.task(&task.id)?;
            current.status = status.into();
            current.stage = status.into();
            current.progress = 37.0;
            current.stage_progress = Some(42.0);
            current.speed = Some(1024.0);
            current.eta = Some(60.0);
            app.db.save_task(&current)?;
            let expected = serde_json::to_value(&current)?;
            let retried = app.command("tasks.retry", json!({"id":task.id})).await?;
            assert_eq!(retried, current.public());
            assert_eq!(serde_json::to_value(app.db.task(&task.id)?)?, expected);
            assert_eq!(app.runners.lock().unwrap()[&task.id].handle.id(), runner);
            assert!(
                app.command("tasks.resume", json!({"id":task.id}))
                    .await
                    .is_err()
            );
        }
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn priority_changes_real_wait_order_and_survives_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "output");
        let app = App::open(config.clone()).await?;
        let mut first = tests::paused_task(Default::default());
        let mut second = tests::paused_task(Default::default());
        first.status = "queued".into();
        second.status = "queued".into();
        app.db.insert_task(&first)?;
        app.db.insert_task(&second)?;
        let slots = Arc::new(Semaphore::new(0));
        let cancel = CancellationToken::new();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        let mut handles = vec![];
        for task in [&first, &second] {
            let (runner_app, slots, cancel, sender, id) = (
                app.clone(),
                slots.clone(),
                cancel.clone(),
                sender.clone(),
                task.id.clone(),
            );
            handles.push(tokio::spawn(async move {
                if let Ok(permit) = runner_app.task_permit(&id, "test", &slots, &cancel).await {
                    let _ = sender.send((id, permit)).await;
                }
            }));
            tokio::time::timeout(Duration::from_secs(2), async {
                while app
                    .queued_slots
                    .lock()
                    .unwrap()
                    .get("test")
                    .map_or(0, VecDeque::len)
                    < handles.len()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        app.command("tasks.prioritize", json!({"id":second.id}))
            .await?;
        slots.add_permits(1);
        let (id, permit) = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await?
            .context("No queued task started")?;
        assert_eq!(id, second.id);
        cancel.cancel();
        drop(permit);
        for handle in handles {
            handle.await?;
        }
        first.status = "paused".into();
        second = app.db.task(&second.id)?;
        second.status = "paused".into();
        app.db.save_task(&first)?;
        app.db.save_task(&second)?;
        app.shutdown().await?;
        drop(app);
        let app = App::open(config).await?;
        assert!(app.db.task(&second.id)?.priority > app.db.task(&first.id)?.priority);
        let mut legacy = serde_json::to_value(&first)?;
        for field in ["priority", "live", "destination"] {
            legacy.as_object_mut().unwrap().remove(field);
        }
        let legacy: Task = serde_json::from_value(legacy)?;
        assert_eq!(legacy.priority, 0);
        assert!(!legacy.live);
        assert!(legacy.destination.is_none());
        first.status = "queued".into();
        second.status = "queued".into();
        app.db.save_task(&first)?;
        app.db.save_task(&second)?;
        app.shutdown().await?;
        drop(app);
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let mut events = app.subscribe();
        let started = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = events.recv().await?;
                if event.kind == "task.upsert" && event.data["status"] == "probing" {
                    return Ok::<_, anyhow::Error>(event.data["id"].clone());
                }
            }
        })
        .await??;
        assert_eq!(
            started, second.id,
            "Restart did not restore queue priority before starting tasks"
        );
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn current_retry_refreshes_snapshots_and_retains_partial_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let tools = root.path().join("tools");
        std::fs::create_dir(&tools)?;
        for name in ["yt-dlp", "ffmpeg", "ffprobe", "qjs"] {
            std::fs::write(
                tools.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                name,
            )?;
        }
        let app = App::open(AppConfig {
            data_dir: root.path().join("data"),
            download_dir: root.path().join("output"),
            tool_dir: Some(tools),
        })
        .await?;
        let _blocked = app.metadata.clone().acquire_many_owned(3).await?;
        let mut task = tests::paused_task(app.freeze_tools().await?);
        task.url = "https://example.test/video?p=2&signature=keep-original".into();
        task.cookie_snapshot = Some(format!("task-cookie:{}", task.id));
        task.proxy_snapshot = Some(format!("task-proxy:{}", task.id));
        app.credentials
            .put_secret(task.cookie_snapshot.as_ref().unwrap(), "old cookie")?;
        app.credentials
            .put_secret(task.proxy_snapshot.as_ref().unwrap(), "http://127.0.0.1:1")?;
        app.db.insert_task(&task)?;
        let partial = app
            .config
            .data_dir
            .join("tasks")
            .join(&task.id)
            .join("sources/previous/source-0.mp4.part");
        std::fs::create_dir_all(partial.parent().unwrap())?;
        std::fs::write(&partial, b"resume bytes")?;
        let checkpoint = app
            .config
            .data_dir
            .join("tasks")
            .join(&task.id)
            .join("sources/download-checkpoint.json");
        std::fs::write(&checkpoint, b"private extraction metadata")?;
        app.save_settings(json!({"downloadOptions":{"quality":"720p","proxy":"http://127.0.0.1:8123","cookieId":"none"}}))?;
        app.command("tasks.retryCurrent", json!({"id":task.id}))
            .await?;
        let current = app.db.task(&task.id)?;
        assert_eq!(current.options.quality, "720p");
        assert!(current.cookie_snapshot.is_none());
        assert_eq!(
            app.runtime_options(&current)?.proxy,
            "http://127.0.0.1:8123"
        );
        assert_eq!(std::fs::read(&partial)?, b"resume bytes");
        assert!(!checkpoint.exists());
        assert!(current.tools.contains_key("yt-dlp"));
        app.stop_task(&task.id, "paused").await?;
        std::fs::write(&checkpoint, b"private extraction metadata")?;
        app.command("tasks.retryCurrent", json!({"id":task.id}))
            .await?;
        assert!(!checkpoint.exists());
        assert_eq!(std::fs::read(&partial)?, b"resume bytes");
        app.stop_task(&task.id, "paused").await?;
        let previous_directory = app.download_directory();
        let next_directory = root.path().join("next-downloads");
        std::fs::create_dir(&next_directory)?;
        app.set_download_directory(&next_directory)?;
        app.command(
            "tasks.retryCurrent",
            json!({"id":task.id,"options":{"quality":"1080p"}}),
        )
        .await?;
        let overridden = app.db.task(&task.id)?;
        assert_eq!(overridden.url, task.url);
        assert_eq!(overridden.options.quality, "1080p");
        assert_ne!(previous_directory, app.download_directory());
        assert_eq!(overridden.download_dir, Some(app.download_directory()));
        assert_eq!(
            app.runtime_options(&overridden)?.proxy,
            "http://127.0.0.1:8123"
        );
        assert_eq!(std::fs::read(&partial)?, b"resume bytes");
        app.stop_task(&task.id, "paused").await?;
        app.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn metadata_query_cancel_is_scoped_and_releases_registration() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = App::open(crate::tests::test_config(root.path(), "output")).await?;
        let first = app.probe_query(&json!({"requestId":"first"}))?;
        let second = app.probe_query(&json!({"requestId":"second"}))?;
        assert!(app.probe_query(&json!({"requestId":"first"})).is_err());
        app.command("probe.cancel", json!({"id":"first"})).await?;
        assert!(first.token.is_cancelled());
        assert!(!second.token.is_cancelled());
        drop(first);
        assert!(app.probe_query(&json!({"requestId":"first"})).is_ok());
        drop(second);
        app.shutdown().await?;
        Ok(())
    }
}
