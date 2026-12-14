use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

pub struct Initialization {
    receiver: watch::Receiver<Option<Result<(), String>>>,
    pub closing: AtomicBool,
}

impl Initialization {
    pub fn new() -> (Self, watch::Sender<Option<Result<(), String>>>) {
        let (sender, receiver) = watch::channel(None);
        (
            Self {
                receiver,
                closing: AtomicBool::new(false),
            },
            sender,
        )
    }

    pub async fn wait(&self) -> Result<(), String> {
        let mut receiver = self.receiver.clone();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            if receiver.changed().await.is_err() {
                return receiver.borrow().clone().unwrap_or_else(|| {
                    Err("Application initialization stopped before completion".into())
                });
            }
        }
    }

    pub fn request_close(&self) -> bool {
        !self.closing.swap(true, Ordering::AcqRel)
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    pub fn failed(&self) -> bool {
        match self.receiver.borrow().as_ref() {
            Some(result) => result.is_err(),
            None => self.receiver.has_changed().is_err(),
        }
    }
}

static STARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn install() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |reason| {
        if STARTING.load(std::sync::atomic::Ordering::Relaxed) {
            report(&reason.to_string());
        }
        previous(reason);
    }));
}

pub fn ready() {
    STARTING.store(false, std::sync::atomic::Ordering::Relaxed);
}

fn write_report(directories: &[PathBuf], message: &str) -> Option<PathBuf> {
    let report = format!(
        "Huifa Media Downloader {} startup failed\n{}\n",
        env!("CARGO_PKG_VERSION"),
        huifa_core::process::redact(message)
    );
    for directory in directories {
        let path = directory.join("startup-error.log");
        if std::fs::create_dir_all(directory).is_ok() && std::fs::write(&path, &report).is_ok() {
            return Some(path);
        }
    }
    None
}

pub fn report(message: &str) {
    let message = huifa_core::process::redact(message);
    let mut directories = Vec::new();
    if let Some(directory) = std::env::var_os("HUIFA_DATA_DIR") {
        directories.push(PathBuf::from(directory));
    }
    if let Some(directory) = std::env::var_os("LOCALAPPDATA") {
        directories.push(PathBuf::from(directory).join("HuifaDownloaderRust"));
    }
    directories.push(std::env::temp_dir().join("HuifaDownloaderRust"));
    let log = write_report(&directories, &message)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "无法写入日志 / Could not write the log".into());
    let text = format!(
        "启动失败，请将错误信息和日志提供给开发者。\nStartup failed. Please share this error and the log file.\n\n{message}\n\n日志 / Log: {log}"
    );
    eprintln!("{text}");
    #[cfg(windows)]
    {
        use windows::{
            Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
            core::{PCWSTR, w},
        };
        let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        // Startup can fail before a WebView exists, so use a native dialog.
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                w!("Huifa Media Downloader"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn early_and_late_waiters_agree_even_if_the_initializer_disconnects() {
        for terminal in [Some(Ok(())), Some(Err("Database unavailable".into())), None] {
            for early in [0, 1, 4, 8] {
                let (initialization, sender) = Initialization::new();
                let initialization = std::sync::Arc::new(initialization);
                let mut readers = tokio::task::JoinSet::new();
                let ready = std::sync::Arc::new(tokio::sync::Barrier::new(early + 1));
                for _ in 0..early {
                    let (init, ready) = (initialization.clone(), ready.clone());
                    readers.spawn(async move {
                        ready.wait().await;
                        init.wait().await
                    });
                }
                ready.wait().await;
                tokio::task::yield_now().await;
                assert!(!initialization.failed() && readers.try_join_next().is_none());
                if let Some(result) = &terminal {
                    sender.send(Some(result.clone())).unwrap();
                    assert_eq!(initialization.failed(), result.is_err());
                    assert_eq!(&initialization.wait().await, result);
                }
                drop(sender);
                let expected = terminal.clone().unwrap_or_else(|| {
                    Err("Application initialization stopped before completion".into())
                });
                assert_eq!(initialization.failed(), expected.is_err());
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    for _ in 0..early {
                        assert_eq!(readers.join_next().await.unwrap().unwrap(), expected);
                    }
                    assert_eq!(initialization.wait().await, expected);
                })
                .await
                .expect("a disconnected initializer must release all waiters");
            }
        }
    }

    #[test]
    fn initialization_close_request_is_idempotent() {
        let (initialization, _sender) = Initialization::new();
        assert!(!initialization.is_closing());
        assert!(initialization.request_close());
        assert!(initialization.is_closing());
        assert!(!initialization.request_close());
        assert!(initialization.is_closing());
    }

    #[test]
    fn startup_reports_keep_the_cause_only_in_the_first_writable_directory() {
        for blocked in 0u8..8 {
            let root = tempfile::tempdir().unwrap();
            let dirs = ["data", "local", "temp"].map(|name| root.path().join(name));
            for (index, dir) in dirs.iter().enumerate() {
                if blocked & (1 << index) != 0 {
                    std::fs::write(dir, b"original data").unwrap();
                }
            }
            let expected = dirs
                .iter()
                .find(|dir| !dir.is_file())
                .map(|dir| dir.join("startup-error.log"));
            for cause in [
                "Could not initialize database: HTTP 403",
                "Storage unavailable",
                "窗口初始化失败",
            ] {
                let message = format!("{cause} https://example.test?token=secret");
                let path = write_report(&dirs, &message);
                assert_eq!(path, expected);
                if let Some(path) = path {
                    let report = std::fs::read_to_string(path).unwrap();
                    assert!(report.contains(env!("CARGO_PKG_VERSION")) && report.contains(cause));
                    assert!(!report.contains("secret"));
                }
                for (index, dir) in dirs.iter().enumerate() {
                    assert_eq!(
                        dir.join("startup-error.log").exists(),
                        expected == Some(dir.join("startup-error.log"))
                    );
                    if blocked & (1 << index) != 0 {
                        assert_eq!(std::fs::read(dir).unwrap(), b"original data");
                    }
                }
            }
        }
    }
}
