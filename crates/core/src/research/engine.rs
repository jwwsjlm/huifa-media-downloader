use super::*;
use std::{collections::HashMap, path::PathBuf, sync::OnceLock, time::SystemTime};

pub(super) struct Engine {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    pub(super) version: String,
    pub(super) extractors: Vec<Value>,
    pub(super) providers: Vec<Value>,
    extractor_text: OnceLock<Vec<String>>,
    provider_text: OnceLock<Vec<String>>,
}

impl Engine {
    pub(super) fn list(&self, operation: &str, query: &str, offset: usize, limit: usize) -> Value {
        let (key, items, search) = if operation == "list_extractors" {
            ("extractors", &self.extractors, &self.extractor_text)
        } else {
            ("providers", &self.providers, &self.provider_text)
        };
        let end = offset.saturating_add(limit);
        let (values, total) = if query.is_empty() {
            let len = items.len();
            (items[offset.min(len)..end.min(len)].to_vec(), len)
        } else {
            // Search the same JSON fields as before, serializing each inventory only once.
            let query = query.to_lowercase();
            let labels =
                search.get_or_init(|| items.iter().map(|v| v.to_string().to_lowercase()).collect());
            let mut matches = items
                .iter()
                .zip(labels)
                .filter(|(_, label)| label.contains(&query));
            let mut total = 0;
            let mut values = Vec::new();
            for (value, _) in &mut matches {
                if (offset..end).contains(&total) {
                    values.push(value.clone());
                }
                total += 1;
            }
            (values, total)
        };
        let mut result =
            json!({"version":self.version,"total":total,"nextOffset":(end < total).then_some(end)});
        result[key] = Value::Array(values);
        result
    }
}

impl App {
    pub(super) async fn research_engine(&self, cancel: &CancellationToken) -> Result<Arc<Engine>> {
        let path = self.tool("yt-dlp")?;
        let metadata = std::fs::metadata(&path)?;
        let modified = metadata.modified().ok();
        if let Some(engine) = self
            .research_state
            .engine
            .lock()
            .unwrap()
            .as_ref()
            .filter(|engine| {
                engine.path == path && engine.modified == modified && engine.size == metadata.len()
            })
        {
            return Ok(engine.clone());
        }
        let read = async |flag: &str, bytes, seconds| {
            let args = ["--ignore-config", "--encoding", "utf-8", flag].map(str::to_owned);
            process::run_limited_text(&path, &args, cancel, bytes, Duration::from_secs(seconds))
                .await
                .map(|output| output.stdout)
        };
        let version = read("--version", 64 * 1024, 20).await?.trim().to_owned();
        let mut extractors =
            parse_extractors(&read("--list-extractors", 4 * 1024 * 1024, 30).await?);
        let output = read("--extractor-descriptions", 4 * 1024 * 1024, 30).await?;
        let providers = parse_providers(&output);
        let mut descriptions: HashMap<_, _> = output
            .lines()
            .filter_map(|line| line.split_once(": "))
            .collect();
        for extractor in &mut extractors {
            if let Some(description) = descriptions.remove(text(extractor, "id")) {
                extractor["description"] =
                    json!(description.split(" (e.g.").next().unwrap_or(description));
            }
        }
        let engine = Arc::new(Engine {
            path,
            modified,
            size: metadata.len(),
            version,
            extractors,
            providers,
            extractor_text: OnceLock::new(),
            provider_text: OnceLock::new(),
        });
        *self.research_state.engine.lock().unwrap() = Some(engine.clone());
        Ok(engine)
    }
}

fn parse_extractors(source: &str) -> Vec<Value> {
    source
        .lines()
        .filter(|line| !line.starts_with(char::is_whitespace) && !line.is_empty())
        .map(|line| {
            let (name, broken) = line
                .strip_suffix(" (CURRENTLY BROKEN)")
                .map_or((line, false), |name| (name, true));
            json!({"id":name,"name":name,"knownBroken":broken})
        })
        .collect()
}

fn parse_providers(source: &str) -> Vec<Value> {
    source.lines().filter_map(|line| {
        let (id, description) = line.split_once(": ")?;
        let prefix = description.split('"').find(|part| part.ends_with(':') && part[..part.len()-1].chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))?.trim_end_matches(':');
        if prefix.is_empty() { return None; }
        Some(json!({"id":id,"name":id,"searchPrefix":prefix,"description":description.split(" (e.g.").next().unwrap_or(description)}))
    }).collect()
}

pub(super) fn search_provider<'a>(providers: &'a [Value], requested: &str) -> Result<&'a Value> {
    let prefix = match requested {
        "" | "youtube" => "ytsearch",
        "bilibili" => "bilisearch",
        "soundcloud" => "scsearch",
        "niconico" => "nicosearch",
        value => value,
    };
    providers
        .iter()
        .find(|provider| {
            text(provider, "id") == requested || text(provider, "searchPrefix") == prefix
        })
        .context("Search provider is unavailable in the current yt-dlp; call list_search_providers")
}

pub(super) fn search_home(provider: &Value) -> &'static str {
    match text(provider, "searchPrefix") {
        "ytsearch" | "ytsearchdate" => "https://www.youtube.com/",
        "bilisearch" => "https://www.bilibili.com/",
        "scsearch" => "https://soundcloud.com/",
        "nicosearch" | "nicosearchdate" => "https://www.nicovideo.jp/",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn engine_descriptions_discover_searches_without_random_examples() -> Result<()> {
        let providers = parse_providers(
            "youtube:search: YouTube search; \"ytsearch:\" prefix (e.g. \"ytsearch10:cute kittens\")\nBiliBili:search: Bilibili search; \"bilisearch:\" prefix (e.g. \"bilisearch5:cats\")\ngeneric: Generic downloader\n",
        );
        assert_eq!(providers.len(), 2);
        assert_eq!(
            text(search_provider(&providers, "bilibili")?, "searchPrefix"),
            "bilisearch"
        );
        assert_eq!(
            text(search_provider(&providers, "")?, "id"),
            "youtube:search"
        );
        assert!(search_provider(&providers, "unknown").is_err());
        assert!(!json!(providers).to_string().contains("cute kittens"));
        assert_eq!(
            parse_extractors("youtube\nbroken (CURRENTLY BROKEN)\ngeneric\n")[1]["knownBroken"],
            true
        );
        Ok(())
    }
}
