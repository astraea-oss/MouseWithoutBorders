//! What phone sessions share for file transfer: the settings, sends waiting
//! for a phone to connect, and the recent transfers the CLI lists.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result};
use edge_common::FilesConfig;
use edge_files::{
    manifest::Limits,
    sender::{OutgoingFile, Sender, Source},
};
use edge_protocol::{FilesMode, ManifestEntry};
use tokio::sync::watch;

/// Recent transfers kept for `transfers`.
const KEPT: usize = 50;

#[derive(Debug, Clone)]
pub(crate) struct FilesSettings {
    pub download_dir: PathBuf,
    pub records_dir: PathBuf,
    pub limits: Limits,
    pub mode: FilesMode,
    /// Shown on the phone: "Downloads/hyprKvm on Tera".
    pub label: String,
}

impl FilesSettings {
    pub fn from_config(config: &FilesConfig, device_name: &str, state_dir: &Path) -> Self {
        let download_dir = config.download_path();
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let shown = download_dir
            .strip_prefix(&home)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| download_dir.clone());
        Self {
            label: format!("{} on {device_name}", shown.display()),
            download_dir,
            records_dir: state_dir.join("files"),
            limits: Limits {
                max_file_bytes: config.max_file_bytes,
                ..Limits::default()
            },
            mode: if config.auto_accept_phones {
                FilesMode::AutoAccept
            } else {
                FilesMode::Ask
            },
        }
    }
}

/// One transfer as `transfers` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransferView {
    pub id: [u8; 16],
    /// The phone's key, to route commands to its session.
    pub phone: String,
    pub phone_name: String,
    pub incoming: bool,
    pub state: String,
    pub files: Vec<String>,
    /// Each file's size, in order (files go in order).
    pub sizes: Vec<u64>,
    /// Files that were already there, byte for byte, and not saved again.
    pub duplicates: u32,
    pub done_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone)]
pub(crate) struct FilesHub {
    inner: Arc<Inner>,
}

/// Called when a phone's offer waits for an answer (to show the popup).
pub(crate) type OnAsk = Arc<dyn Fn() + Send + Sync>;

struct Inner {
    settings: FilesSettings,
    /// Accept from phones without asking; starts from the settings and can
    /// change while running.
    auto_accept: AtomicBool,
    on_ask: Mutex<Option<OnAsk>>,
    /// Sends waiting for (or being retried on) each phone, by key.
    outgoing: Mutex<HashMap<String, VecDeque<Sender>>>,
    transfers: Mutex<BTreeMap<[u8; 16], (u64, TransferView)>>,
    clock: Mutex<u64>,
    watch: watch::Sender<Vec<TransferView>>,
}

impl FilesHub {
    pub fn new(settings: FilesSettings) -> Self {
        let (watch, _) = watch::channel(Vec::new());
        Self {
            inner: Arc::new(Inner {
                auto_accept: AtomicBool::new(settings.mode == FilesMode::AutoAccept),
                on_ask: Mutex::new(None),
                settings,
                outgoing: Mutex::default(),
                transfers: Mutex::default(),
                clock: Mutex::new(0),
                watch,
            }),
        }
    }

    /// Subscribes to the recent transfer list, updated on every change.
    pub fn subscribe(&self) -> watch::Receiver<Vec<TransferView>> {
        self.inner.watch.subscribe()
    }

    pub fn settings(&self) -> &FilesSettings {
        &self.inner.settings
    }

    /// Ask, or accept without asking, as of now.
    pub fn mode(&self) -> FilesMode {
        if self.inner.auto_accept.load(Ordering::Relaxed) {
            FilesMode::AutoAccept
        } else {
            FilesMode::Ask
        }
    }

    /// Takes effect for the next offer on every session.
    pub fn set_auto_accept(&self, enabled: bool) {
        self.inner.auto_accept.store(enabled, Ordering::Relaxed);
    }

    pub fn on_ask(&self, hook: OnAsk) {
        *self.inner.on_ask.lock().expect("on_ask") = Some(hook);
    }

    /// An offer is waiting for the person.
    pub fn asking(&self) {
        let hook = self.inner.on_ask.lock().expect("on_ask").clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Queues files for a phone; a running session picks them up.
    pub fn queue_send(&self, phone: &str, phone_name: &str, paths: &[PathBuf]) -> Result<[u8; 16]> {
        anyhow::ensure!(!paths.is_empty(), "no files to send");
        let mut files = Vec::new();
        for path in paths {
            files.push(LocalSource::open(path)?);
        }
        let id = edge_files::new_transfer_id();
        let names: Vec<String> = files.iter().map(|file| file.entry.name.clone()).collect();
        let sizes: Vec<u64> = files.iter().map(|file| file.entry.size).collect();
        let total = files.iter().map(|file| file.entry.size).sum();
        let sender = Sender::new(id, files, unix_ms());
        self.inner
            .outgoing
            .lock()
            .expect("outgoing")
            .entry(phone.to_string())
            .or_default()
            .push_back(sender);
        self.update(TransferView {
            id,
            phone: phone.into(),
            phone_name: phone_name.into(),
            incoming: false,
            state: "waiting for the phone".into(),
            files: names,
            sizes,
            duplicates: 0,
            done_bytes: 0,
            total_bytes: total,
        });
        Ok(id)
    }

    /// Takes the next send for a phone, if any.
    pub fn take_send(&self, phone: &str) -> Option<Sender> {
        self.inner
            .outgoing
            .lock()
            .expect("outgoing")
            .get_mut(phone)?
            .pop_front()
    }

    /// Puts an unfinished send back, to be retried on the next connection.
    pub fn return_send(&self, phone: &str, sender: Sender) {
        if sender.should_retry(unix_ms()) {
            self.inner
                .outgoing
                .lock()
                .expect("outgoing")
                .entry(phone.to_string())
                .or_default()
                .push_front(sender);
        }
    }

    /// Drops a queued send that hasn't started.
    pub fn cancel_queued(&self, id: [u8; 16]) -> bool {
        let mut outgoing = self.inner.outgoing.lock().expect("outgoing");
        for queue in outgoing.values_mut() {
            let before = queue.len();
            queue.retain(|sender| sender.transfer_id() != id);
            if queue.len() != before {
                return true;
            }
        }
        false
    }

    pub fn update(&self, view: TransferView) {
        let mut clock = self.inner.clock.lock().expect("clock");
        *clock += 1;
        let mut transfers = self.inner.transfers.lock().expect("transfers");
        transfers.insert(view.id, (*clock, view));
        while transfers.len() > KEPT {
            let oldest = transfers
                .iter()
                .min_by_key(|(_, (when, _))| *when)
                .map(|(id, _)| *id)
                .expect("not empty");
            transfers.remove(&oldest);
        }
        let list = sorted_transfers(&transfers);
        // Publish while holding the transfers lock so concurrent updates
        // cannot overtake each other, and use `send_replace` so headless
        // runs with 0 subscribers still store the latest transfer list.
        let _ = self.inner.watch.send_replace(list);
    }

    /// Changes one transfer's view in place.
    pub fn modify(&self, id: [u8; 16], change: impl FnOnce(&mut TransferView)) {
        let view = self
            .inner
            .transfers
            .lock()
            .expect("transfers")
            .get(&id)
            .map(|(_, view)| view.clone());
        if let Some(mut view) = view {
            change(&mut view);
            self.update(view);
        }
    }

    /// Recent transfers, newest first.
    pub fn list(&self) -> Vec<TransferView> {
        let transfers = self.inner.transfers.lock().expect("transfers");
        sorted_transfers(&transfers)
    }

    /// The transfer whose id starts with `prefix` (hex).
    pub fn find(&self, prefix: &str) -> Option<TransferView> {
        let prefix = prefix.to_ascii_lowercase();
        let matches: Vec<TransferView> = self
            .list()
            .into_iter()
            .filter(|view| hex::encode(view.id).starts_with(&prefix))
            .collect();
        (matches.len() == 1).then(|| matches[0].clone())
    }
}

fn sorted_transfers(transfers: &BTreeMap<[u8; 16], (u64, TransferView)>) -> Vec<TransferView> {
    let mut list: Vec<(u64, TransferView)> = transfers.values().cloned().collect();
    list.sort_by_key(|(when, _)| std::cmp::Reverse(*when));
    list.into_iter().map(|(_, view)| view).collect()
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// A local file being sent: read in place, and checked to still be the same
/// file (device, inode, size, modification time) before a resume.
struct LocalSource {
    file: std::fs::File,
    path: PathBuf,
    identity: (u64, u64, u64, i64),
}

impl LocalSource {
    fn open(path: &Path) -> Result<OutgoingFile> {
        let file =
            std::fs::File::open(path).with_context(|| format!("can't open {}", path.display()))?;
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.is_file(),
            "{} isn't a regular file",
            path.display()
        );
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let entry = ManifestEntry {
            index: 0,
            mime: mime_for(&name).into(),
            name,
            size: metadata.len(),
            modified_ms: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_millis() as u64),
        };
        let identity = identity(&metadata);
        Ok(OutgoingFile {
            entry,
            source: Box::new(Self {
                file,
                path: path.to_path_buf(),
                identity,
            }),
        })
    }
}

fn identity(metadata: &std::fs::Metadata) -> (u64, u64, u64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
    )
}

impl Source for LocalSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read_at(buf, offset)
    }

    fn unchanged(&mut self) -> std::io::Result<bool> {
        Ok(identity(&std::fs::metadata(&self.path)?) == self.identity)
    }
}

/// A MIME type from the extension, for the phone's gallery decision.
fn mime_for(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("heic") => "image/heic",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mp3") => "audio/mpeg",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// A desktop notification, best effort.
pub(crate) async fn notify(summary: &str, body: &str) {
    // Tests must never post on the desktop of whoever runs them.
    if cfg!(test) {
        return;
    }
    let Ok(connection) = zbus::Connection::session().await else {
        return;
    };
    let hints: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
    let _ = connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "edge-kvm",
                0_u32,
                "document-save",
                summary,
                body,
                Vec::<&str>::new(),
                hints,
                8000_i32,
            ),
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn subscribe_pushes_updates_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let hub = FilesHub::new(FilesSettings::from_config(
            &FilesConfig::default(),
            "Lua",
            dir.path(),
        ));
        let mut rx = hub.subscribe();
        assert!(rx.borrow().is_empty());

        hub.update(TransferView {
            id: [1; 16],
            phone: "aa:bb".into(),
            phone_name: "Pixel".into(),
            incoming: true,
            state: "receiving".into(),
            files: vec!["a.jpg".into()],
            sizes: vec![10],
            duplicates: 0,
            done_bytes: 5,
            total_bytes: 10,
        });
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().len(), 1);
        assert_eq!(rx.borrow()[0].id, [1; 16]);

        hub.update(TransferView {
            id: [2; 16],
            phone: "aa:bb".into(),
            phone_name: "Pixel".into(),
            incoming: false,
            state: "sending".into(),
            files: vec!["b.jpg".into()],
            sizes: vec![20],
            duplicates: 0,
            done_bytes: 0,
            total_bytes: 20,
        });
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().len(), 2);
        assert_eq!(rx.borrow()[0].id, [2; 16]);
    }
}
