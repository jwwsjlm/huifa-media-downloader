use crate::model::{Media, Task};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(crate) struct Database {
    connection: Mutex<Connection>,
    #[cfg(test)]
    task_reads: std::sync::atomic::AtomicUsize,
}

fn task_record(db: &Connection, id: &str, state: &str, media: Option<&str>) -> Result<Task> {
    let mut task: Task = serde_json::from_str(state)?;
    if matches!(task.status.as_str(), "completed" | "retained") {
        if task.completed_at.is_none() {
            let completed: Option<String> = db
                .query_row(
                    "SELECT timestamp FROM task_logs WHERE task_id=?1 AND message LIKE 'Task status: completed; stage: %' ORDER BY seq DESC LIMIT 1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            task.completed_at =
                completed.filter(|time| chrono::DateTime::parse_from_rfc3339(time).is_ok());
        }
        if let Some(record) = media {
            let media: Media = serde_json::from_str(record)?;
            task.size = Some(media.size);
            task.media_info = media.media_info.or(task.media_info);
        } else if let Some(publication) = task.publication.as_ref().filter(|p| p.committed) {
            task.size = Some(publication.size);
        }
        if let Some(info) = task.media_info.as_mut() {
            info.size = task.size;
        }
    }
    Ok(task)
}

fn index_task(db: &Connection, task: &Task) -> Result<()> {
    let key = if task.kind == "assets" || task.kind == "media" && !task.conversion {
        crate::download_key(&task.url).ok()
    } else {
        None
    };
    // SQLite integers are signed. Equal-width big-endian bytes preserve all u64 priorities.
    db.prepare_cached("INSERT OR REPLACE INTO task_index VALUES(?1,?2,?3,?4,?5,?6)")?
        .execute(params![
            task.id,
            task.kind,
            key,
            task.status,
            task.priority.to_be_bytes(),
            task.is_reusable_download()
        ])?;
    Ok(())
}

const MEDIA_BY_ID: &str = "SELECT id,task_id,record FROM media WHERE id=?1";
const MEDIA_FOR_TASK: &str = "SELECT id,task_id,record FROM media WHERE task_id=?1";

fn media_record(row: &rusqlite::Row<'_>) -> Result<Media> {
    let mut media: Media = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
    // Older publications could replace the JSON without changing the SQLite primary key.
    row.get_ref(0)?.as_str()?.clone_into(&mut media.id);
    row.get_ref(1)?.as_str()?.clone_into(&mut media.task_id);
    Ok(media)
}

fn read_media(db: &Connection, sql: &str, id: &str) -> Result<Option<Media>> {
    let mut query = db.prepare_cached(sql)?;
    let mut rows = query.query([id])?;
    rows.next()?.map(media_record).transpose()
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= 1,
            "Database schema version {version} is newer than this application supports"
        );
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
             PRAGMA temp_store=MEMORY;",
        )?;
        if version == 0 {
            connection.execute_batch("BEGIN IMMEDIATE;
                CREATE TABLE tasks(id TEXT PRIMARY KEY,state TEXT NOT NULL);
                CREATE TABLE media(id TEXT PRIMARY KEY,task_id TEXT NOT NULL UNIQUE,record TEXT NOT NULL);
                CREATE TABLE settings(id INTEGER PRIMARY KEY CHECK(id=1),value TEXT NOT NULL);
                INSERT INTO settings VALUES(1,'{}'); PRAGMA user_version=1; COMMIT;")?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS task_logs(seq INTEGER PRIMARY KEY,task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,timestamp TEXT NOT NULL,level TEXT NOT NULL,message TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS task_logs_by_task ON task_logs(task_id,seq);
             CREATE TEMP TABLE task_index(task_id TEXT PRIMARY KEY,kind TEXT NOT NULL,key TEXT,
                status TEXT NOT NULL,priority BLOB NOT NULL,reusable INTEGER NOT NULL) WITHOUT ROWID;
             CREATE INDEX temp.by_source ON task_index(kind,key);
             CREATE INDEX temp.by_status ON task_index(status);
             CREATE INDEX temp.by_priority ON task_index(priority) WHERE status <> 'retained';",
        )?;
        Ok(Self {
            connection: Mutex::new(connection),
            #[cfg(test)]
            task_reads: Default::default(),
        })
    }
    pub fn tasks(&self) -> Result<Vec<Task>> {
        self.visible_tasks(0, usize::MAX)
    }
    pub fn tasks_including_retained(&self) -> Result<Vec<Task>> {
        self.task_rows(
            "SELECT tasks.id,tasks.state,media.record FROM tasks
            LEFT JOIN media ON media.task_id=tasks.id ORDER BY tasks.rowid DESC",
            [],
        )
    }

    fn task_rows(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Task>> {
        let db = self.connection.lock().unwrap();
        let mut query = db.prepare_cached(sql)?;
        let mut rows = query.query(params)?;
        let mut tasks = Vec::new();
        while let Some(row) = rows.next()? {
            #[cfg(test)]
            self.task_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tasks.push(task_record(
                &db,
                row.get_ref(0)?.as_str()?,
                row.get_ref(1)?.as_str()?,
                row.get_ref(2)?.as_str_or_null()?,
            )?);
        }
        Ok(tasks)
    }

    pub fn tasks_by_status(&self, statuses: &[&str]) -> Result<Vec<Task>> {
        self.task_rows(
            "SELECT tasks.id,tasks.state,media.record FROM task_index
            JOIN tasks ON tasks.id=task_index.task_id LEFT JOIN media ON media.task_id=tasks.id
            WHERE status IN (SELECT value FROM json_each(?1)) ORDER BY tasks.rowid DESC",
            [serde_json::to_string(statuses)?],
        )
    }

    // Bulk commands need to read each task again after stopping its runner.
    pub fn task_ids_by_status(&self, statuses: &[&str]) -> Result<Vec<String>> {
        let db = self.connection.lock().unwrap();
        let mut query = db.prepare_cached(
            "SELECT tasks.id FROM task_index JOIN tasks ON tasks.id=task_index.task_id
             WHERE status IN (SELECT value FROM json_each(?1)) ORDER BY tasks.rowid DESC",
        )?;
        Ok(query
            .query_map([serde_json::to_string(statuses)?], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn visible_tasks(&self, offset: usize, count: usize) -> Result<Vec<Task>> {
        // Keep tasks as the outer loop so SQLite walks rowids backwards and stops
        // at LIMIT. Starting from by_priority forces a sort of the entire history.
        self.task_rows(
            "SELECT tasks.id,tasks.state,media.record FROM tasks
             CROSS JOIN task_index ON task_index.task_id=tasks.id LEFT JOIN media ON media.task_id=tasks.id
             WHERE status <> 'retained' ORDER BY tasks.rowid DESC LIMIT ?1 OFFSET ?2",
            [sql_count(count), sql_count(offset)],
        )
    }

    pub fn next_priority(&self) -> Result<u64> {
        let highest: Option<[u8; 8]> = self.connection.lock().unwrap().query_row(
            "SELECT MAX(priority) FROM task_index WHERE status <> 'retained'",
            [],
            |row| row.get(0),
        )?;
        highest
            .map_or(0, u64::from_be_bytes)
            .checked_add(1)
            .context("Queue priority limit reached")
    }

    pub fn restore_tasks(&self) -> Result<Vec<Task>> {
        // App::open holds the data lock, and task runners start after this index is rebuilt.
        let tasks = self.tasks_including_retained()?;
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        for task in &tasks {
            index_task(&transaction, task)?;
        }
        transaction.commit()?;
        Ok(tasks)
    }

    pub fn download_candidate(&self, kind: &str, key: &str) -> Result<Option<Task>> {
        // Prefer the newest reusable row. Only decode the winning task and media.
        Ok(self.task_rows(
            "SELECT tasks.id,tasks.state,media.record FROM tasks LEFT JOIN media ON media.task_id=tasks.id
             WHERE tasks.rowid = (
                SELECT t.rowid FROM task_index i JOIN tasks t ON t.id=i.task_id
                WHERE i.kind=?1 AND i.key=?2 AND (?1 <> 'assets' OR i.status <> 'retained')
                ORDER BY i.reusable DESC, t.rowid DESC LIMIT 1
             )", [kind, key],
        )?.pop())
    }

    pub fn task(&self, id: &str) -> Result<Task> {
        self.find_task(id)?.context("Task does not exist")
    }
    pub fn find_task(&self, id: &str) -> Result<Option<Task>> {
        #[cfg(test)]
        self.task_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let db = self.connection.lock().unwrap();
        let mut query = db.prepare_cached("SELECT tasks.state,media.record FROM tasks LEFT JOIN media ON media.task_id=tasks.id WHERE tasks.id=?1")?;
        let mut rows = query.query([id])?;
        rows.next()?
            .map(|row| {
                task_record(
                    &db,
                    id,
                    row.get_ref(0)?.as_str()?,
                    row.get_ref(1)?.as_str_or_null()?,
                )
            })
            .transpose()
    }
    #[cfg(test)]
    pub(crate) fn task_read_count(&self) -> usize {
        self.task_reads.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn insert_task(&self, task: &Task) -> Result<()> {
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        transaction.execute(
            "INSERT INTO tasks VALUES(?1,?2)",
            params![task.id, serde_json::to_string(task)?],
        )?;
        index_task(&transaction, task)?;
        crate::task_logs::record_changes(&transaction, None, task)?;
        transaction.commit()?;
        Ok(())
    }
    pub fn save_task(&self, task: &Task) -> Result<()> {
        self.store_task(task, false).map(drop)
    }
    pub fn save_runner_update(&self, task: &Task) -> Result<Value> {
        Ok(self.store_task(task, true)?.public())
    }
    fn store_task<'a>(&self, task: &'a Task, runner: bool) -> Result<Cow<'a, Task>> {
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        let previous: Option<String> = transaction
            .query_row("SELECT state FROM tasks WHERE id=?1", [&task.id], |row| {
                row.get(0)
            })
            .optional()?;
        let previous: Task = serde_json::from_str(&previous.context("Task does not exist")?)?;
        // A stale stage change must not undo a promotion or a late preview.
        // Explicit re-admission can still replace the whole record.
        let mut saved = Cow::Borrowed(task);
        if runner && task.priority != previous.priority {
            saved.to_mut().priority = previous.priority;
        }
        if runner && task.thumbnail.is_none() && previous.thumbnail.is_some() {
            saved.to_mut().thumbnail.clone_from(&previous.thumbnail);
        }
        let task = saved.as_ref();
        let changed = transaction.execute(
            "UPDATE tasks SET state=?2 WHERE id=?1",
            params![task.id, serde_json::to_string(task)?],
        )?;
        ensure!(changed == 1, "Task does not exist");
        if previous.url != task.url
            || previous.kind != task.kind
            || previous.conversion != task.conversion
            || previous.priority != task.priority
            || previous.status != task.status
        {
            index_task(&transaction, task)?;
        }
        crate::task_logs::record_changes(&transaction, Some(&previous), task)?;
        transaction.commit()?;
        Ok(saved)
    }
    pub fn append_task_log(&self, id: &str, entry: &crate::task_logs::Entry) -> Result<()> {
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        let exists = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )?;
        ensure!(exists, "Task does not exist");
        crate::task_logs::append(&transaction, id, entry)?;
        transaction.commit()?;
        Ok(())
    }
    pub fn task_logs(&self, id: &str) -> Result<Vec<crate::task_logs::Entry>> {
        let db = self.connection.lock().unwrap();
        let mut query = db.prepare(
            "SELECT timestamp,level,message FROM task_logs WHERE task_id=?1 ORDER BY seq",
        )?;
        Ok(query
            .query_map([id], |row| {
                Ok(crate::task_logs::Entry {
                    timestamp: row.get(0)?,
                    level: row.get(1)?,
                    message: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn remove_task(&self, task: &Task, delete_media: bool) -> Result<()> {
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        let retained = !delete_media
            && transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM media WHERE task_id=?1)",
                [&task.id],
                |row| row.get::<_, bool>(0),
            )?;
        if retained {
            // Library media still needs its source metadata and frozen tools after queue removal.
            let mut task = task.clone();
            task.status = "retained".into();
            task.cookie_snapshot = None;
            task.proxy_snapshot = None;
            task.publication = None;
            transaction.execute(
                "UPDATE tasks SET state=?2 WHERE id=?1",
                params![task.id, serde_json::to_string(&task)?],
            )?;
            index_task(&transaction, &task)?;
        } else {
            transaction.execute("DELETE FROM tasks WHERE id=?1", [&task.id])?;
            transaction.execute("DELETE FROM task_index WHERE task_id=?1", [&task.id])?;
        }
        if delete_media {
            transaction.execute("DELETE FROM media WHERE task_id=?1", [&task.id])?;
        }
        transaction.commit()?;
        Ok(())
    }
    pub fn media(&self) -> Result<Vec<Media>> {
        let db = self.connection.lock().unwrap();
        let mut query =
            db.prepare_cached("SELECT id,task_id,record FROM media ORDER BY rowid DESC")?;
        let mut rows = query.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(media_record(row)?);
        }
        Ok(result)
    }
    pub fn media_by_id(&self, id: &str) -> Result<Media> {
        self.find_media(id)?.context("Media does not exist")
    }
    pub fn find_media(&self, id: &str) -> Result<Option<Media>> {
        read_media(&self.connection.lock().unwrap(), MEDIA_BY_ID, id)
    }
    pub fn media_page(&self, offset: usize, count: usize, search: &str) -> Result<Vec<Media>> {
        // SQLite's built-in LOWER only folds ASCII. Preserve the existing Unicode and
        // title/filename boundary semantics, stopping after the first extra match.
        let search = search.to_lowercase();
        let db = self.connection.lock().unwrap();
        let mut query = db.prepare_cached(
            "SELECT id,task_id,record FROM media ORDER BY rowid LIMIT ?1 OFFSET ?2",
        )?;
        let bounds = if search.is_empty() {
            [sql_count(count), sql_count(offset)]
        } else {
            [-1, 0]
        };
        let mut rows = query.query(bounds)?;
        let mut skip = if search.is_empty() { 0 } else { offset };
        let mut page = Vec::new();
        while page.len() < count
            && let Some(row) = rows.next()?
        {
            let media = media_record(row)?;
            if !search.is_empty()
                && !format!("{} {}", media.title, media.filename)
                    .to_lowercase()
                    .contains(&search)
            {
                continue;
            }
            if skip > 0 {
                skip -= 1;
            } else {
                page.push(media);
            }
        }
        Ok(page)
    }
    pub fn append_media_asset(&self, id: &str, asset: PathBuf) -> Result<Media> {
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        let mut media =
            read_media(&transaction, MEDIA_BY_ID, id)?.context("Media does not exist")?;
        media.assets.push(asset);
        transaction.execute(
            "UPDATE media SET record=?2 WHERE id=?1",
            params![id, serde_json::to_string(&media)?],
        )?;
        transaction.commit()?;
        Ok(media)
    }
    pub fn media_for_task(&self, id: &str) -> Result<Option<Media>> {
        read_media(&self.connection.lock().unwrap(), MEDIA_FOR_TASK, id)
    }
    pub fn save_media_info(
        &self,
        id: &str,
        path: &Path,
        info: &crate::model::MediaInfo,
    ) -> Result<()> {
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        if let Some(mut media) = read_media(&transaction, MEDIA_FOR_TASK, id)?
            && media.path == path
        {
            media.media_info = Some(info.clone());
            transaction.execute(
                "UPDATE media SET record=?2 WHERE task_id=?1",
                params![id, serde_json::to_string(&media)?],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }
    pub fn complete(&self, task: &Task, media: &Media) -> Result<Media> {
        ensure!(task.id == media.task_id, "Media belongs to another task");
        let mut db = self.connection.lock().unwrap();
        let transaction = db.transaction()?;
        let mut media = media.clone();
        if task.media_info.is_some() {
            media.media_info = task.media_info.clone();
        }
        if let Some(latest) = read_media(&transaction, MEDIA_FOR_TASK, &task.id)? {
            // ON CONFLICT(task_id) replaces the JSON but retains the SQL primary key.
            media.id = latest.id;
            if task.conversion {
                for asset in latest.assets {
                    if !media.assets.contains(&asset) {
                        media.assets.push(asset);
                    }
                }
            }
        }
        if let Some(destination) = task.destination.as_ref().filter(|value| value.confirmed) {
            let mut replaced = destination.replaced_tasks();
            replaced.sort();
            replaced.dedup();
            for id in replaced.into_iter().filter(|id| id != &task.id) {
                let state: Option<String> = transaction
                    .query_row("SELECT state FROM tasks WHERE id=?1", [&id], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if let Some(state) = state {
                    let mut previous: Task = serde_json::from_str(&state)?;
                    ensure!(
                        matches!(
                            previous.status.as_str(),
                            "completed" | "retained" | "failed" | "processing_failed" | "cancelled"
                        ),
                        "Another task started using the destination; original results were preserved"
                    );
                    previous.output_path = None;
                    previous.publication = None;
                    previous.destination = None;
                    previous.size = None;
                    previous.stage("failed", "result_replaced", None);
                    previous.error = Some("This result was replaced by another source after confirmation. Download again to restore it.".into());
                    transaction.execute("DELETE FROM media WHERE task_id=?1", [&id])?;
                    transaction.execute(
                        "UPDATE tasks SET state=?2 WHERE id=?1",
                        params![id, serde_json::to_string(&previous)?],
                    )?;
                    index_task(&transaction, &previous)?;
                    crate::task_logs::record_changes(
                        &transaction,
                        Some(&serde_json::from_str::<Task>(&state)?),
                        &previous,
                    )?;
                }
            }
        }
        transaction.execute("INSERT INTO media VALUES(?1,?2,?3) ON CONFLICT(task_id) DO UPDATE SET record=excluded.record",params![media.id,media.task_id,serde_json::to_string(&media)?])?;
        if task
            .destination
            .as_ref()
            .is_some_and(|value| value.confirmed)
        {
            let states = {
                let mut query = transaction.prepare("SELECT state FROM tasks WHERE id<>?1")?;
                query
                    .query_map([&task.id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for state in states {
                let mut other: Task = serde_json::from_str(&state)?;
                let count = other.previous_outputs.len();
                other
                    .previous_outputs
                    .retain(|path| *path != media.path && !media.assets.contains(path));
                if other.previous_outputs.len() != count {
                    transaction.execute(
                        "UPDATE tasks SET state=?2 WHERE id=?1",
                        params![other.id, serde_json::to_string(&other)?],
                    )?;
                }
            }
        }
        let updated = transaction.execute(
            "UPDATE tasks SET state=?2 WHERE id=?1",
            params![task.id, serde_json::to_string(task)?],
        )?;
        ensure!(updated == 1, "Task does not exist");
        index_task(&transaction, task)?;
        transaction.commit()?;
        Ok(media)
    }
    pub fn settings(&self) -> Result<Value> {
        let db = self.connection.lock().unwrap();
        let value: Option<String> = db
            .query_row("SELECT value FROM settings WHERE id=1", [], |r| r.get(0))
            .optional()?;
        Ok(value
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or(json!({})))
    }
    pub fn activate_cookie(&self, id: &str) -> Result<()> {
        self.connection.lock().unwrap().execute(
            "UPDATE settings SET value=json_set(value, '$.downloadOptions.cookieId', ?1) WHERE id=1",
            [id],
        )?;
        Ok(())
    }

    pub fn save_settings(&self, value: &Value) -> Result<()> {
        let db = self.connection.lock().unwrap();
        let current: String =
            db.query_row("SELECT value FROM settings WHERE id=1", [], |r| r.get(0))?;
        let current: Value = serde_json::from_str(&current)?;
        let mut value = value.clone();
        let object = value
            .as_object_mut()
            .context("settings must be an object")?;
        // Full drafts must not roll back the listener or preferences saved independently.
        for key in ["mcp", "uiPreferences"] {
            object.remove(key);
            if let Some(saved) = current.get(key) {
                object.insert(key.into(), saved.clone());
            }
        }
        db.execute(
            "UPDATE settings SET value=?1 WHERE id=1",
            [serde_json::to_string(&value)?],
        )?;
        Ok(())
    }
    pub fn save_mcp_settings(&self, config: &Value) -> Result<()> {
        self.connection.lock().unwrap().execute(
            "UPDATE settings SET value=json_set(value, '$.mcp', json(?1)) WHERE id=1",
            [serde_json::to_string(config)?],
        )?;
        Ok(())
    }
    pub fn save_ui_preferences(&self, preferences: &Value) -> Result<()> {
        let db = self.connection.lock().unwrap();
        let current: String =
            db.query_row("SELECT value FROM settings WHERE id=1", [], |r| r.get(0))?;
        let mut current: Value = serde_json::from_str(&current)?;
        if !current["uiPreferences"].is_object() {
            current["uiPreferences"] = json!({});
        }
        current["uiPreferences"].as_object_mut().unwrap().extend(
            preferences
                .as_object()
                .context("preferences must be an object")?
                .clone(),
        );
        db.execute(
            "UPDATE settings SET value=?1 WHERE id=1",
            [serde_json::to_string(&current)?],
        )?;
        Ok(())
    }
    pub fn checkpoint(&self) -> Result<()> {
        self.connection
            .lock()
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
}

fn sql_count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]
        #[test]
        fn republication_keeps_the_catalog_id_and_all_concurrent_conversion_assets(
            conversion in any::<bool>(), size in any::<u64>(),
            additions in prop::collection::vec(0u8..6, 1..14)
        ) {
            let db = Database::open(Path::new(":memory:")).unwrap();
            let mut task = crate::tests::paused_task(Default::default());
            db.insert_task(&task).unwrap();
            let mut record = Media {
                id: "original".into(), task_id: task.id.clone(), title: "Audit".into(),
                filename: "video.mp4".into(), size: 1, duration: 1.0, path: "video.mp4".into(),
                assets: vec![], media_info: None,
            };
            db.complete(&task, &record).unwrap();
            let mut expected = Vec::new();
            // Older ON CONFLICT writes could leave the JSON ID out of sync
            // with the primary key. Every catalog read must agree immediately.
            db.connection.lock().unwrap().execute(
                "UPDATE media SET record=json_set(record,'$.id','stale','$.taskId','stale-owner') WHERE task_id=?1",
                [&task.id],
            ).unwrap();
            prop_assert_eq!(db.media_by_id("original").unwrap().id, "original");
            prop_assert_eq!(db.media_by_id("original").unwrap().task_id, task.id.clone());
            prop_assert_eq!(db.media_for_task(&task.id).unwrap().unwrap().id, "original");
            prop_assert_eq!(&db.media().unwrap()[0].id, "original");
            prop_assert_eq!(&db.media_page(0, 1, "audit").unwrap()[0].id, "original");
            for n in additions {
                let path = PathBuf::from(format!("封面-{n}.jpg"));
                db.append_media_asset(&record.id, path.clone()).unwrap();
                if conversion && !expected.contains(&path) { expected.push(path); }
            }
            record.id = "replacement".into();
            record.size = size;
            task.conversion = conversion;
            let committed = db.complete(&task, &record).unwrap();
            prop_assert_eq!(&committed.id, "original");
            prop_assert_eq!(&committed.assets, &expected);
            prop_assert_eq!(committed.size, size);
            let reloaded = db.media_by_id(&committed.id).unwrap();
            prop_assert_eq!(reloaded.public(), committed.public());
            prop_assert_eq!(&reloaded.assets, &expected);
            prop_assert!(db.find_media("replacement").unwrap().is_none());
            prop_assert_eq!(db.media().unwrap().len(), 1);
            record.task_id = "unrelated".into();
            prop_assert!(db.complete(&task, &record).is_err());
            db.remove_task(&task, true).unwrap();
            record.task_id = task.id.clone();
            prop_assert!(db.complete(&task, &record).is_err());
            prop_assert!(db.media().unwrap().is_empty());
        }

        #[test]
        fn queue_indexes_match_replay_after_arbitrary_mutations(
            ops in prop::collection::vec((0u8..6, 0usize..12, any::<u64>(), any::<bool>(), 0u8..3), 1..36)
        ) {
            let db = Database::open(Path::new(":memory:")).unwrap();
            let statuses = ["queued","probing","downloading","processing","waiting_processing","paused","failed",
                "cancelled","processing_failed","completed","retained"];
            let mut model: Vec<Task> = Vec::new();
            for (id, status, priority, assets, source) in ops {
                let id = id.to_string();
                let position = model.iter().position(|task| task.id == id);
                if let Some(&status) = statuses.get(status) {
                    let mut task = crate::tests::paused_task(Default::default());
                    task.id = id;
                    task.url = format!("https://example.test/{source}");
                    task.priority = priority;
                    task.kind = if assets { "assets" } else { "media" }.into();
                    task.status = status.into();
                    if let Some(index) = position {
                        db.save_task(&task).unwrap();
                        model[index] = task;
                    } else {
                        db.insert_task(&task).unwrap();
                        model.insert(0, task);
                    }
                } else if let Some(index) = position {
                    db.remove_task(&model.remove(index), true).unwrap();
                }
                let visible = model.iter().filter(|t| t.status != "retained");
                prop_assert_eq!(db.next_priority().ok(), visible.clone().map(|t| t.priority).max().unwrap_or(0).checked_add(1));
                let ids = |tasks: Vec<Task>| tasks.into_iter().map(|t| t.id).collect::<Vec<_>>();
                let before = db.task_read_count();
                prop_assert_eq!(ids(db.tasks().unwrap()), visible.clone().map(|t| t.id.clone()).collect::<Vec<_>>());
                prop_assert_eq!(db.task_read_count() - before, visible.clone().count());
                prop_assert_eq!(ids(db.visible_tasks(1, 3).unwrap()), visible.skip(1).take(3).map(|t| t.id.clone()).collect::<Vec<_>>());
                prop_assert_eq!(ids(db.tasks_by_status(Task::PENDING).unwrap()), model.iter()
                    .filter(|t| statuses[..5].contains(&t.status.as_str())).map(|t| t.id.clone()).collect::<Vec<_>>());
                let before = db.task_read_count();
                for filter in [Task::PENDING, &["paused"], &[]] {
                    prop_assert_eq!(db.task_ids_by_status(filter).unwrap(), model.iter()
                        .filter(|t| filter.contains(&t.status.as_str())).map(|t| t.id.clone()).collect::<Vec<_>>());
                }
                prop_assert_eq!(db.task_read_count(), before);
                let url = format!("https://example.test/{source}");
                let kind = if assets { "assets" } else { "media" };
                let mut matching = model.iter().filter(|t| t.kind == kind && t.url == url && !(assets && t.status == "retained"));
                let candidate = matching.clone().find(|t| statuses[..6].contains(&t.status.as_str())).or_else(|| matching.next());
                let before = db.task_read_count();
                let actual = db.download_candidate(kind, &crate::download_key(&url).unwrap()).unwrap();
                prop_assert_eq!(actual.as_ref().map(|t| &t.id), candidate.map(|t| &t.id));
                prop_assert!(db.task_read_count() - before <= 1);
            }
        }
    }

    #[test]
    #[ignore = "isolated task lookup benchmark; run with --release --ignored --nocapture"]
    fn active_task_lookup_performance() -> Result<()> {
        if std::env::var("HUIFA_PERF").ok().as_deref() != Some("1") {
            return Ok(());
        }
        ensure!(!cfg!(debug_assertions), "Run the benchmark with --release");
        let temp = tempfile::tempdir()?;
        let db = Database::open(&temp.path().join("catalog.sqlite3"))?;
        let mut task = crate::tests::paused_task(Default::default());
        task.stage("downloading", "downloading_video_1", None);
        db.insert_task(&task)?;
        {
            let connection = db.connection.lock().unwrap();
            connection.execute("DELETE FROM task_logs", [])?;
            for _ in 0..501 {
                connection.execute(
                    "INSERT INTO task_logs(task_id,timestamp,level,message) VALUES(?1,'2026-10-20T00:00:00Z','info','Task status: downloading; stage: downloading_video_1')",
                    [&task.id],
                )?;
            }
        }
        let old_lookup = || -> Result<Task> {
            let connection = db.connection.lock().unwrap();
            let (state, media, _completed): (String, Option<String>, Option<String>) = connection.query_row(
                "SELECT tasks.state,media.record,(SELECT timestamp FROM task_logs WHERE task_id=tasks.id AND message LIKE 'Task status: completed; stage: %' ORDER BY seq DESC LIMIT 1) FROM tasks LEFT JOIN media ON media.task_id=tasks.id WHERE tasks.id=?1",
                [&task.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            task_record(&connection, &task.id, &state, media.as_deref())
        };
        assert_eq!(
            serde_json::to_value(old_lookup()?)?,
            serde_json::to_value(db.task(&task.id)?)?
        );
        let measure = |lookup: &dyn Fn() -> Result<Task>| -> Result<f64> {
            let mut samples = Vec::new();
            for sample in 0..6 {
                let start = std::time::Instant::now();
                for _ in 0..1000 {
                    std::hint::black_box(lookup()?);
                }
                if sample > 0 {
                    samples.push(start.elapsed());
                }
            }
            samples.sort_unstable();
            Ok(samples[2].as_secs_f64() * 1000.0)
        };
        println!(
            "PERF active task lookup: 501 non-completion logs; 1000 lookups/sample; 1 warmup + 5 samples; median old={:.3}ms new={:.3}ms",
            measure(&old_lookup)?,
            measure(&|| db.task(&task.id))?,
        );
        Ok(())
    }
    #[test]
    fn task_reads_skip_completion_logs_when_recovery_is_unneeded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::open(&temp.path().join("catalog.sqlite3"))?;
        let time = "2026-10-18T15:25:00+00:00";
        let mut expected = Vec::new();
        for status in [
            "queued",
            "probing",
            "downloading",
            "waiting_processing",
            "processing",
            "paused",
            "failed",
            "processing_failed",
            "cancelled",
            "completed",
            "retained",
        ] {
            let mut task = crate::tests::paused_task(Default::default());
            task.status = status.into();
            task.completed_at = matches!(status, "completed" | "retained").then(|| time.into());
            db.insert_task(&task)?;
            expected.push(task);
        }
        db.connection
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE task_logs")?;
        for task in &expected {
            assert_eq!(
                serde_json::to_value(db.task(&task.id)?)?,
                serde_json::to_value(task)?
            );
        }
        let records = db.tasks_including_retained()?;
        assert_eq!(records.len(), expected.len());
        for task in &expected {
            assert_eq!(
                serde_json::to_value(records.iter().find(|record| record.id == task.id))?,
                serde_json::to_value(Some(task))?
            );
        }
        assert_eq!(db.tasks()?.len(), expected.len() - 1);
        Ok(())
    }
    #[test]
    fn legacy_completion_time_uses_only_recorded_completion_events() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::open(&temp.path().join("catalog.sqlite3"))?;
        let mut task = crate::tests::paused_task(Default::default());
        task.stage("completed", "completed", Some(100.0));
        task.completed_at = None;
        db.insert_task(&task)?;
        let time = "2026-10-18T15:25:00+00:00";
        db.connection.lock().unwrap().execute(
            "UPDATE task_logs SET timestamp=?1 WHERE task_id=?2",
            params![time, task.id],
        )?;
        assert_eq!(db.task(&task.id)?.completed_at.as_deref(), Some(time));
        assert_eq!(db.tasks()?[0].completed_at.as_deref(), Some(time));
        task.status = "retained".into();
        db.connection.lock().unwrap().execute(
            "UPDATE tasks SET state=?1 WHERE id=?2",
            params![serde_json::to_string(&task)?, task.id],
        )?;
        assert_eq!(db.task(&task.id)?.completed_at.as_deref(), Some(time));
        assert_eq!(
            db.tasks_including_retained()?[0].completed_at.as_deref(),
            Some(time)
        );
        db.connection.lock().unwrap().execute(
            "UPDATE task_logs SET timestamp='invalid timestamp' WHERE task_id=?1",
            [&task.id],
        )?;
        assert!(db.task(&task.id)?.completed_at.is_none());
        assert!(db.tasks_including_retained()?[0].completed_at.is_none());
        db.connection
            .lock()
            .unwrap()
            .execute("DELETE FROM task_logs WHERE task_id=?1", [&task.id])?;
        assert!(db.task(&task.id)?.completed_at.is_none());
        task.stage("queued", "queued", None);
        db.save_task(&task)?;
        assert!(db.task(&task.id)?.completed_at.is_none());
        Ok(())
    }
    #[test]
    fn legacy_completed_task_sizes_follow_media_without_reading_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::open(&temp.path().join("catalog.sqlite3"))?;
        let mut task = crate::tests::paused_task(Default::default());
        task.stage("completed", "completed", Some(100.0));
        task.size = Some(1);
        db.insert_task(&task)?;
        let media = Media {
            media_info: Some(crate::model::MediaInfo {
                height: Some(2160),
                size: Some(1),
                ..Default::default()
            }),
            id: "legacy-media".into(),
            task_id: task.id.clone(),
            title: "Video".into(),
            filename: "missing.mp4".into(),
            size: 654321,
            duration: 10.0,
            path: temp.path().join("missing.mp4"),
            assets: vec![],
        };
        db.complete(&task, &media)?;
        let loaded = db.task(&task.id)?;
        assert_eq!(loaded.public()["size"], 654321);
        assert_eq!(loaded.public()["mediaInfo"]["size"], 654321);
        assert_eq!(loaded.public()["mediaInfo"]["height"], 2160);
        assert_eq!(db.tasks()?[0].size, Some(654321));
        assert!(loaded.source_info.is_none());
        assert!(
            !serde_json::to_string(&loaded.public())?
                .contains(&temp.path().to_string_lossy().to_string())
        );
        Ok(())
    }
    #[test]
    fn single_media_queries_preserve_results_and_ignore_unrelated_corrupt_records() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::open(&temp.path().join("catalog.sqlite3"))?;
        let media = Media {
            media_info: None,
            id: "media-1".into(),
            task_id: "task-1".into(),
            title: "Original".into(),
            filename: "video.mp4".into(),
            size: 1234,
            duration: 12.0,
            path: temp.path().join("video.mp4"),
            assets: vec![temp.path().join("cover.jpg")],
        };
        {
            let connection = db.connection.lock().unwrap();
            connection.execute(
                "INSERT INTO media VALUES(?1,?2,?3)",
                params![media.id, media.task_id, serde_json::to_string(&media)?],
            )?;
            connection.execute(
                "INSERT INTO media VALUES('broken-media','broken-task','invalid-json')",
                [],
            )?;
        }
        assert_eq!(
            serde_json::to_value(db.media_by_id("media-1")?)?,
            serde_json::to_value(&media)?
        );
        assert_eq!(
            serde_json::to_value(db.media_for_task("task-1")?.unwrap())?,
            serde_json::to_value(&media)?
        );
        assert_eq!(
            db.media_by_id("missing").unwrap_err().to_string(),
            "Media does not exist"
        );
        assert!(db.media_for_task("missing")?.is_none());
        assert!(db.media_by_id("broken-media").is_err());
        assert!(db.media_for_task("broken-task").is_err());
        let edited = db.append_media_asset(&media.id, temp.path().join("edited.jpg"))?;
        assert_eq!(edited.assets.len(), 2);
        assert_eq!(db.media_for_task("task-1")?.unwrap().assets, edited.assets);
        Ok(())
    }
    #[test]
    fn rejects_future_schema_without_mutating_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("future.sqlite3");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA user_version=99; CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES('keep');").unwrap();
        drop(db);
        assert!(Database::open(&path).is_err());
        let db = Connection::open(path).unwrap();
        assert_eq!(
            db.query_row("SELECT value FROM sentinel", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "keep"
        );
    }
}
