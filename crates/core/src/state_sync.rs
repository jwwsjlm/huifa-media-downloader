use crate::Event;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_EVENTS: usize = 2048;
const MAX_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct History {
    pub(crate) epoch: uuid::Uuid,
    pub(crate) revision: u64,
    floor: u64,
    bytes: usize,
    events: VecDeque<(Event, usize)>,
}

impl Default for History {
    fn default() -> Self {
        // Keep the clock-based cursor for older clients. Only the epoch identifies the history.
        static LAST: AtomicU64 = AtomicU64::new(0);
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        LAST.fetch_max(clock, Ordering::SeqCst);
        Self::starting_at(LAST.fetch_add(1, Ordering::SeqCst) + 1)
    }
}

impl History {
    fn starting_at(revision: u64) -> Self {
        Self {
            epoch: uuid::Uuid::new_v4(),
            revision,
            floor: revision,
            bytes: 0,
            events: VecDeque::new(),
        }
    }

    #[cfg(all(test, windows))]
    pub(crate) fn retained(&self) -> (usize, usize) {
        (self.events.len(), self.bytes)
    }

    pub(crate) fn push(&mut self, kind: &str, data: Value) -> Event {
        self.revision += 1;
        let event = Event {
            kind: kind.into(),
            data,
            epoch: self.epoch,
            revision: self.revision,
        };
        let bytes = serde_json::to_vec(&event).map_or(MAX_BYTES + 1, |value| value.len());
        self.bytes += bytes;
        self.events.push_back((event.clone(), bytes));
        while self.events.len() > MAX_EVENTS || self.bytes > MAX_BYTES {
            if let Some((removed, bytes)) = self.events.pop_front() {
                self.bytes -= bytes;
                self.floor = removed.revision;
            }
        }
        event
    }

    pub(crate) fn sync(&self, since: u64) -> Value {
        let reset = since < self.floor || since > self.revision;
        let events: Vec<_> = if reset {
            vec![]
        } else {
            self.events
                .iter()
                // Retained revisions are contiguous; jump directly to the unread suffix.
                .skip((since - self.floor) as usize)
                .map(|(event, _)| event)
                .collect()
        };
        json!({"revision":self.revision,"reset":reset,"events":events})
    }

    pub(crate) fn sync_client(&self, since: u64, epoch: Option<&Value>) -> Value {
        if let Some(epoch) = epoch
            && epoch.as_str().and_then(|s| uuid::Uuid::parse_str(s).ok()) != Some(self.epoch)
        {
            return json!({"revision":self.revision, "reset":true, "events":[]});
        }
        self.sync(since)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_cursor_alone_cannot_distinguish_overlapping_processes() {
        let mut previous = History::starting_at(11);
        for index in 0..3 {
            previous.push("task.upsert", json!({"id":format!("old-{index}")}));
        }
        let mut restarted = History::starting_at(12);
        for index in 0..2 {
            restarted.push("task.upsert", json!({"id":format!("new-{index}")}));
        }
        assert_eq!(
            restarted.sync(previous.revision),
            json!({"revision":14,"reset":false,"events":[]})
        );
        for since in 11..=15 {
            for foreign in [json!(previous.epoch), json!("invalid"), Value::Null] {
                let result = restarted.sync_client(since, Some(&foreign));
                assert_eq!(result["reset"], true);
                assert_eq!(result["events"], json!([]));
            }
            assert_eq!(
                restarted.sync_client(since, Some(&json!(restarted.epoch))),
                restarted.sync(since)
            );
        }
    }

    #[test]
    fn history_is_ordered_bounded_and_detects_restarts() {
        let mut history = History::default();
        let initial = history.revision;
        assert!(initial < 9_007_199_254_740_991);
        assert_eq!(history.sync(initial)["events"], json!([]));
        history.push("task.remove", json!({"id":"one"}));
        history.push("settings.updated", json!({"analysisThreads":4}));
        let reply = history.sync(initial);
        assert_eq!(reply["reset"], false);
        assert_eq!(reply["events"][0]["revision"], initial + 1);
        assert_eq!(reply["events"][1]["revision"], initial + 2);
        assert_eq!(
            history.sync(initial + 1)["events"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(history.sync(history.revision + 1)["reset"], true);
        assert_eq!(History::default().sync(initial)["reset"], true);
        for _ in 0..MAX_EVENTS {
            history.push("task.upsert", Value::Null);
        }
        assert_eq!(history.sync(initial)["reset"], true);
        assert_eq!(history.events.len(), MAX_EVENTS);
        history.push("large", json!("x".repeat(MAX_BYTES)));
        assert!(history.events.is_empty());
        assert_eq!(history.bytes, 0);
        assert_eq!(history.sync(history.revision)["reset"], false);
    }

    #[tokio::test]
    async fn snapshot_cursor_replays_public_mutations_and_rejects_invalid_cursors()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::tests::test_config(root.path(), "downloads");
        let app = crate::App::open(config.clone()).await?;
        let snapshot = app
            .command("snapshot", json!({"includeTools":false}))
            .await?;
        let since = snapshot["revision"].as_u64().unwrap();
        let mut task = crate::tests::paused_task(Default::default());
        app.db.insert_task(&task)?;
        app.save_task(&task)?;
        task.stage("completed", "completed", Some(100.0));
        app.save_task(&task)?;
        app.command("settings.save", json!({"settings":{"analysisThreads":4}}))
            .await?;
        app.command("tasks.delete", json!({"id":task.id})).await?;
        let sync = app.command("state.sync", json!({"since":since})).await?;
        assert!(snapshot["epoch"].is_string());
        assert_eq!(
            app.command(
                "state.sync",
                json!({"since":since, "epoch":snapshot["epoch"]})
            )
            .await?,
            sync
        );
        assert_eq!(sync["reset"], false);
        let events = sync["events"].as_array().unwrap();
        assert!(
            events
                .iter()
                .all(|event| event["epoch"] == snapshot["epoch"])
        );
        assert_eq!(events[0]["kind"], "task.upsert");
        assert_eq!(events[1]["data"]["status"], "completed");
        assert_eq!(events.last().unwrap()["kind"], "task.remove");
        assert!(
            events
                .iter()
                .enumerate()
                .all(|(index, event)| event["revision"] == since + index as u64 + 1)
        );
        for invalid in [Value::Null, json!(-1), json!(1.5), json!("1")] {
            assert!(
                app.command("state.sync", json!({"since":invalid}))
                    .await
                    .is_err()
            );
        }
        app.shutdown().await?;
        drop(app);
        let app = crate::App::open(config).await?;
        assert_eq!(
            app.command("state.sync", json!({"since":since})).await?["reset"],
            true
        );
        app.shutdown().await?;
        Ok(())
    }

    #[test]
    fn suffix_matches_revision_filter_after_ring_wrap_and_byte_eviction() {
        for sizes in [
            vec![0; MAX_EVENTS * 2],
            vec![MAX_BYTES / 3; 4],
            vec![0, MAX_BYTES],
            vec![0, MAX_BYTES, 1, 0],
            vec![],
        ] {
            let mut history = History::default();
            let produced: Vec<_> = sizes
                .into_iter()
                .enumerate()
                .map(|(index, size)| history.push("test", json!([index, "x".repeat(size)])))
                .collect();
            let retained: Vec<_> = produced
                .iter()
                .rev()
                .take(MAX_EVENTS)
                .scan(0, |total, event| {
                    *total += serde_json::to_vec(event).unwrap().len();
                    Some((event, *total))
                })
                .take_while(|(_, total)| *total <= MAX_BYTES)
                .map(|(event, _)| event)
                .collect();
            #[cfg(windows)]
            {
                let bytes = retained
                    .iter()
                    .map(|event| serde_json::to_vec(event).unwrap().len())
                    .sum();
                assert_eq!(history.retained(), (retained.len(), bytes));
            }
            let revision = history.revision;
            let floor = revision - retained.len() as u64;
            let mut cursors = vec![
                floor - 1,
                floor,
                floor + 1,
                floor.midpoint(revision),
                revision,
                revision + 1,
            ];
            cursors.sort_unstable();
            cursors.dedup();
            for since in cursors {
                let reset = !(floor..=revision).contains(&since);
                let events: Vec<_> = retained
                    .iter()
                    .rev()
                    .copied()
                    .filter(|event| !reset && event.revision > since)
                    .collect();
                assert_eq!(
                    history.sync(since),
                    json!({"revision":revision,"reset":reset,"events":events})
                );
            }
        }
    }

    #[test]
    #[ignore = "opt-in state sync CPU benchmark"]
    fn sync_suffix_benchmark() {
        let mut history = History::default();
        for index in 0..MAX_EVENTS {
            history.push("task.remove", json!(index));
        }
        for unread in [0, 1, 4] {
            let since = history.revision - unread;
            let baseline = || {
                let since = std::hint::black_box(since);
                let events: Vec<_> = history
                    .events
                    .iter()
                    .filter(|(event, _)| event.revision > since)
                    .map(|(event, _)| event)
                    .collect();
                json!({"revision":history.revision,"reset":false,"events":events})
            };
            assert_eq!(baseline(), history.sync(since));
            for sample in 0..5 {
                let start = std::time::Instant::now();
                for _ in 0..20000 {
                    std::hint::black_box(baseline());
                }
                let before = start.elapsed();
                let start = std::time::Instant::now();
                for _ in 0..20000 {
                    std::hint::black_box(history.sync(std::hint::black_box(since)));
                }
                println!(
                    "SYNC_PERF unread={unread} sample={sample} before_ms={} after_ms={}",
                    before.as_secs_f64() * 1000.0,
                    start.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
    }
}
