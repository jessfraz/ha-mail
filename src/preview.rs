mod disk;

use crate::{
    error::Error,
    models::{Binding, ListQuery, MailItem},
    stable::{DocumentKind, ProviderError, ProviderItem, Stable},
    store::Store,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::Path,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Mutex, OnceCell, Semaphore},
    time::Instant,
};

const CACHE_ENTRIES: usize = 32;
const MEMORY_TTL: Duration = Duration::from_secs(600);
const MAX_JPEG: u64 = 384 * 1024;
const RECENT_SCANS: u32 = 16;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct ScanKey {
    pub instance: uuid::Uuid,
    pub item: String,
    pub revision: i64,
}

#[derive(Clone, Debug)]
pub(crate) enum ScanError {
    Unbound,
    WrongMailbox,
    Missing,
    Invalid,
    Changed,
    Storage,
    Provider(ProviderError),
    Unavailable,
}
impl ScanError {
    pub(crate) fn retry_after(&self) -> Option<u64> {
        match self {
            Self::Provider(error) if error.code == "provider_rate_limited" => {
                Some(error.retry_after.unwrap_or(60))
            }
            _ => None,
        }
    }

    fn missing_revision(&self) -> bool {
        matches!(self, Self::Changed | Self::Missing)
    }
}

impl ScanKey {
    pub(crate) async fn current(&self, store: &Store) -> Result<(Binding, MailItem), ScanError> {
        let binding = store
            .binding()
            .await
            .map_err(|_| ScanError::Storage)?
            .ok_or(ScanError::Unbound)?;
        if binding.instance_id != self.instance {
            return Err(ScanError::WrongMailbox);
        }
        let item = store.item(&self.item).await.map_err(|error| match error {
            Error::NotFound => ScanError::Missing,
            Error::Invalid(_) => ScanError::Invalid,
            _ => ScanError::Storage,
        })?;
        if item.revision != self.revision || item.scan_status != "completed" || !item.has_pdf {
            return Err(ScanError::Changed);
        }
        Ok((binding, item))
    }

    pub(crate) async fn observed(
        &self,
        store: &Store,
        stable: &Stable,
    ) -> Result<ProviderItem, ScanError> {
        let (binding, expected) = self.current(store).await?;
        let observed = stable
            .item(&self.item, &binding.location_id)
            .await
            .map_err(ScanError::Provider)?;
        let mut snapshot = observed
            .snapshot(expected.observed_at)
            .map_err(ScanError::Provider)?;
        snapshot.first_seen_at = expected.first_seen_at;
        snapshot.revision = expected.revision;
        if snapshot != expected {
            return Err(ScanError::Changed);
        }
        Ok(observed)
    }
}

#[derive(Default)]
pub(crate) struct Warmup {
    next: usize,
    completed: HashSet<ScanKey>,
}

struct Entry {
    created: Instant,
    page: Arc<OnceCell<Result<CachedPage, Failure>>>,
}

struct CachedPage {
    bytes: Arc<Vec<u8>>,
    expires: Instant,
}

struct Failure {
    expires: Instant,
    error: ScanError,
}

impl Entry {
    fn expires(&self) -> Instant {
        match self.page.get() {
            Some(Ok(page)) => page.expires,
            Some(Err(failure)) => failure.expires,
            None => self.created + MEMORY_TTL,
        }
    }
}

pub(crate) struct Previews {
    entries: Arc<Mutex<HashMap<ScanKey, Entry>>>,
    disk: Option<disk::Disk>,
    expiry: OnceLock<tokio::task::JoinHandle<()>>,
    workers: Semaphore,
    provider_not_before: Mutex<Option<Instant>>,
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            disk: None,
            expiry: OnceLock::new(),
            workers: Semaphore::new(2),
            provider_not_before: Mutex::new(None),
        }
    }
}

impl Drop for Previews {
    fn drop(&mut self) {
        if let Some(task) = self.expiry.get() {
            task.abort();
        }
    }
}

impl Previews {
    pub(crate) async fn open(database: &Path) -> Self {
        let disk = disk::Disk::beside(database);
        disk.prune().await;
        let mut previews = Self::default();
        previews.disk = Some(disk);
        previews.start_expiry();
        previews
    }

    pub(crate) async fn close(&self) {
        if let Some(task) = self.expiry.get() {
            task.abort();
        }
        if let Some(disk) = &self.disk {
            disk.close().await;
        }
        self.entries.lock().await.clear();
    }

    fn start_expiry(&self) {
        self.expiry.get_or_init(|| {
            let entries = Arc::downgrade(&self.entries);
            let disk = self.disk.clone();
            tokio::spawn(async move {
                let cadence = Duration::from_secs(30);
                let mut next_prune = Instant::now() + cadence;
                let mut next = next_prune;
                loop {
                    tokio::time::sleep_until(next).await;
                    let Some(entries) = entries.upgrade() else {
                        return;
                    };
                    let now = Instant::now();
                    if now >= next_prune {
                        if let Some(disk) = &disk {
                            disk.prune().await;
                        }
                        next_prune = now + cadence;
                    }
                    let mut entries = entries.lock().await;
                    entries.retain(|_, entry| entry.expires() > now);
                    next = entries
                        .values()
                        .map(Entry::expires)
                        .min()
                        .unwrap_or(next_prune)
                        .min(next_prune);
                }
            })
        });
    }

    pub(crate) async fn available_at(&self) -> Option<Instant> {
        self.provider_not_before
            .lock()
            .await
            .filter(|when| *when > Instant::now())
    }

    pub(crate) async fn defer_provider(&self, seconds: u64) {
        let expires = Instant::now() + Duration::from_secs(seconds);
        let mut paused = self.provider_not_before.lock().await;
        *paused = Some(paused.map_or(expires, |old| old.max(expires)));
    }

    pub(crate) async fn page(
        &self,
        store: &Store,
        stable: &Stable,
        key: &ScanKey,
    ) -> Result<Arc<Vec<u8>>, ScanError> {
        if let Err(error) = key.current(store).await {
            if error.missing_revision() {
                self.remove(key).await;
            }
            return Err(error);
        }
        let page = self
            .get(key, false, || render_scan(store, stable, key))
            .await?;
        if let Err(error) = key.current(store).await {
            if error.missing_revision() {
                self.remove(key).await;
            }
            return Err(error);
        }
        Ok(page)
    }

    pub(crate) async fn warm_recent(
        &self,
        store: &Store,
        stable: &Stable,
        binding: &Binding,
        progress: &mut Warmup,
    ) {
        let Some(disk) = &self.disk else {
            return;
        };
        if self.workers.available_permits() < 2 || self.available_at().await.is_some() {
            return;
        }
        let Ok(page) = store
            .list(&ListQuery {
                status: Some("completed".into()),
                limit: Some(RECENT_SCANS),
                ..ListQuery::default()
            })
            .await
        else {
            return;
        };
        let recent: Vec<_> = page
            .items
            .into_iter()
            .filter(|item| item.has_pdf)
            .map(|item| ScanKey {
                instance: binding.instance_id,
                item: item.id,
                revision: item.revision,
            })
            .collect();
        progress.completed.retain(|key| recent.contains(key));
        let count = recent.len();
        for offset in 0..count {
            let position = (progress.next + offset) % count;
            let key = &recent[position];
            if progress.completed.contains(key) {
                continue;
            }
            if disk.contains(key).await {
                progress.completed.insert(key.clone());
                continue;
            }
            progress.next = (position + 1) % count;
            if self
                .get(key, true, || render_scan(store, stable, key))
                .await
                .is_ok()
            {
                // Expiry or eviction must not cause a recurring background
                // download of an unchanged scan.
                progress.completed.insert(key.clone());
            }
            break;
        }
    }

    async fn remove(&self, key: &ScanKey) {
        self.entries.lock().await.remove(key);
        if let Some(disk) = &self.disk {
            disk.remove(key).await;
        }
    }

    async fn get<F, Fut>(
        &self,
        key: &ScanKey,
        background: bool,
        source: F,
    ) -> Result<Arc<Vec<u8>>, ScanError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, ScanError>>,
    {
        self.start_expiry();
        // Warmup has no place in the interactive queue. Leave a worker free
        // whenever it starts and share a fill if the same page is opened.
        let background_worker = if background {
            if self.workers.available_permits() < 2 {
                return Err(ScanError::Unavailable);
            }
            Some(
                self.workers
                    .try_acquire()
                    .map_err(|_| ScanError::Unavailable)?,
            )
        } else {
            None
        };
        let page = {
            let mut entries = self.entries.lock().await;
            entries.retain(|_, entry| entry.expires() > Instant::now());
            if !entries.contains_key(key) && entries.len() >= CACHE_ENTRIES {
                // Active fills are shared by every waiter and must not be evicted.
                let oldest = entries
                    .iter()
                    .filter(|(_, e)| Arc::strong_count(&e.page) == 1)
                    .min_by_key(|(_, e)| e.created)
                    .map(|(key, _)| key.clone())
                    .ok_or(ScanError::Unavailable)?;
                entries.remove(&oldest);
            }
            entries
                .entry(key.clone())
                .or_insert_with(|| Entry {
                    created: Instant::now(),
                    page: Arc::default(),
                })
                .page
                .clone()
        };
        let result = page
            .get_or_init(|| async {
                if let Some(disk) = &self.disk
                    && let Some((bytes, remaining)) = disk.load(key).await
                {
                    return Ok(CachedPage {
                        bytes: Arc::new(bytes),
                        expires: Instant::now() + remaining.min(MEMORY_TTL),
                    });
                }
                let _worker = match background_worker {
                    Some(permit) => Ok(permit),
                    None => self.workers.acquire().await,
                }
                .map_err(|_| Failure {
                    expires: Instant::now() + Duration::from_secs(15),
                    error: ScanError::Unavailable,
                })?;
                if let Some(expires) = self.available_at().await {
                    return Err(Failure {
                        expires,
                        error: ScanError::Unavailable,
                    });
                }
                match source().await {
                    Ok(bytes) => {
                        let page = CachedPage {
                            bytes: Arc::new(bytes),
                            expires: Instant::now() + MEMORY_TTL,
                        };
                        if let Some(disk) = &self.disk {
                            disk.save(key, page.bytes.clone()).await;
                        }
                        Ok(page)
                    }
                    Err(error) => {
                        let retry_after = error.retry_after();
                        if let Some(seconds) = retry_after {
                            self.defer_provider(seconds).await;
                        }
                        Err(Failure {
                            expires: Instant::now()
                                + Duration::from_secs(retry_after.unwrap_or(15)),
                            error,
                        })
                    }
                }
            })
            .await;
        match result {
            Ok(page) => Ok(page.bytes.clone()),
            Err(failure) => Err(failure.error.clone()),
        }
    }
}

async fn render_scan(store: &Store, stable: &Stable, key: &ScanKey) -> Result<Vec<u8>, ScanError> {
    let observed = key.observed(store, stable).await?;
    let document = stable
        .document(&observed, DocumentKind::Pdf)
        .await
        .map_err(ScanError::Provider)?;
    let bytes = render(document.bytes)
        .await
        .map_err(|_| ScanError::Unavailable)?;
    key.current(store).await?;
    Ok(bytes)
}

fn valid_jpeg(bytes: &[u8]) -> bool {
    bytes.len() as u64 <= MAX_JPEG
        && bytes.starts_with(&[0xff, 0xd8, 0xff])
        && bytes.ends_with(&[0xff, 0xd9])
}

async fn render(pdf: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let invalid = || std::io::Error::other("preview unavailable");
    // The shipped Linux image bounds Poppler's address space independently of
    // PDF compression and the size of embedded source images.
    #[cfg(target_os = "linux")]
    let mut renderer = {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            r#"ulimit -v 524288 && exec pdftoppm "$@""#,
            "pdftoppm",
        ]);
        command
    };
    #[cfg(not(target_os = "linux"))]
    let mut renderer = Command::new("pdftoppm");
    let mut child = renderer
        .args([
            "-f",
            "1",
            "-l",
            "1",
            "-singlefile",
            "-scale-to",
            "512",
            "-jpeg",
            "-jpegopt",
            "quality=80",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().ok_or_else(invalid)?;
    let mut output = child.stdout.take().ok_or_else(invalid)?.take(MAX_JPEG + 1);
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut bytes = Vec::new();
        // Read and write concurrently so neither end can fill a pipe and stall.
        let (_, _, status) = tokio::try_join!(
            async {
                input.write_all(&pdf).await?;
                drop(input);
                Ok(())
            },
            output.read_to_end(&mut bytes),
            child.wait()
        )?;
        if !status.success() || !valid_jpeg(&bytes) {
            return Err(invalid());
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| invalid())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pages(colors: &[&str]) -> Vec<u8> {
        // Plain vector pages, real offsets and xref table. No provider document.
        let mut objects = vec!["<< /Type /Catalog /Pages 2 0 R >>".to_owned()];
        let kids = (0..colors.len())
            .map(|i| format!("{} 0 R", i * 2 + 3))
            .collect::<Vec<_>>()
            .join(" ");
        objects.push(format!(
            "<< /Type /Pages /Kids [{kids}] /Count {} >>",
            colors.len()
        ));
        for (i, color) in colors.iter().enumerate() {
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents {} 0 R >>", i * 2 + 4));
            let stream = format!("{color} rg 0 0 200 300 re f\n");
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}endstream",
                stream.len()
            ));
        }
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = vec![0];
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()));
        for offset in &offsets[1..] {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        ));
        out.into_bytes()
    }

    #[tokio::test]
    async fn concurrent_previews_render_only_page_one_and_reuse_only_the_same_scope() {
        let key = ScanKey {
            instance: uuid::Uuid::now_v7(),
            item: "example".into(),
            revision: 1,
        };
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("mail.sqlite3");
        let previews = Previews::open(&database).await;
        let reads = AtomicUsize::new(0);
        let load = || async {
            reads.fetch_add(1, Ordering::SeqCst);
            render(pages(&["1 0 0", "0 0 1"]))
                .await
                .map_err(|_| ScanError::Unavailable)
        };
        let cold_at = std::time::Instant::now();
        let (first, second) = tokio::join!(
            previews.get(&key, false, load),
            previews.get(&key, false, load)
        );
        let first = first.unwrap();
        assert_eq!(first, second.unwrap());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        println!("cold render and persist: {:?}", cold_at.elapsed());
        drop(previews);
        let previews = Previews::open(&database).await;
        let warm_at = std::time::Instant::now();
        assert_eq!(first, previews.get(&key, false, load).await.unwrap());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        println!("reopened cache load: {:?}", warm_at.elapsed());
        assert_eq!(*first, render(pages(&["1 0 0"])).await.unwrap());
        assert_ne!(*first, render(pages(&["0 0 1"])).await.unwrap());
        previews
            .get(
                &ScanKey {
                    revision: 2,
                    ..key.clone()
                },
                false,
                load,
            )
            .await
            .unwrap();
        previews
            .get(
                &ScanKey {
                    instance: uuid::Uuid::now_v7(),
                    ..key
                },
                false,
                load,
            )
            .await
            .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        assert!(render(b"not a PDF".to_vec()).await.is_err());

        tokio::time::pause();
        tokio::time::advance(MEMORY_TTL + Duration::from_secs(1)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !previews.entries.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_originals_share_one_failure_then_retry() {
        let key = ScanKey {
            instance: uuid::Uuid::now_v7(),
            item: "example".into(),
            revision: 1,
        };
        let previews = Previews::default();
        let reads = AtomicUsize::new(0);
        let unavailable_document = || async {
            reads.fetch_add(1, Ordering::SeqCst);
            Err(ScanError::Unavailable)
        };
        let (first, second) = tokio::join!(
            previews.get(&key, false, unavailable_document),
            previews.get(&key, false, unavailable_document)
        );
        assert!(first.is_err() && second.is_err());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(16)).await;
        assert!(
            previews
                .get(&key, false, unavailable_document)
                .await
                .is_err()
        );
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn restarted_api_reads_private_preview_without_contacting_provider() {
        use crate::{api, models::Environment, stable::Stable, store::Store};
        use sha2::{Digest, Sha256};
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("mail.sqlite3");
        let store = Store::open(&db, Environment::Sandbox, Some("location-a"))
            .await
            .unwrap();
        store
            .ingest_page(
                "location-a",
                &[crate::models::MailItem {
                    id: "example".into(),
                    sender: "Example".into(),
                    received_at: None,
                    first_seen_at: 100,
                    observed_at: 100,
                    archived_at: None,
                    read_at: None,
                    clear_at: None,
                    scan_status: "completed".into(),
                    scan_notice: None,
                    shred_status: None,
                    summary: None,
                    has_envelope: false,
                    has_pdf: true,
                    has_ocr: false,
                    revision: 1,
                }],
                true,
                None,
                true,
            )
            .await
            .unwrap();
        let binding = store.binding().await.unwrap().unwrap();
        store.close().await.unwrap();

        // A valid, synthetic first page left by the previous server process.
        let original = render(pages(&["1 0 0"])).await.unwrap();
        let previews = directory.path().join("mail.sqlite3.previews");
        if !previews.exists() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&previews)
                .unwrap();
        }
        let mut hash = Sha256::new();
        hash.update(binding.instance_id.as_bytes());
        hash.update(1_i64.to_be_bytes());
        hash.update(b"example");
        let digest: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let file = previews.join(format!("{digest}.jpg"));
        let image = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .unwrap();
        (&image).write_all(&original).unwrap();
        image
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60)),
            )
            .unwrap();

        let store = Store::open(&db, Environment::Sandbox, Some("location-a"))
            .await
            .unwrap();
        let offline = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stable = Stable::with_origin(
            "fixture-key",
            &format!("http://{}", offline.local_addr().unwrap()),
        )
        .unwrap();
        drop(offline);
        let server = api::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(
                api::Context::new(store.clone(), stable, Environment::Sandbox, "fixture-owner")
                    .with_integration("fixture-integration"),
            ),
        )
        .unwrap();
        let url = |instance, revision| {
            format!(
                "http://{}/v1/instances/{instance}/items/example/revisions/{revision}/preview",
                server.local_addr()
            )
        };
        let client = reqwest::Client::new();
        let target = url(binding.instance_id, 1);
        assert_eq!(client.get(&target).send().await.unwrap().status(), 401);
        assert_eq!(
            client
                .get(&target)
                .bearer_auth("fixture-integration")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            client
                .get(url(uuid::Uuid::nil(), 1))
                .bearer_auth("fixture-owner")
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        assert_eq!(
            client
                .get(url(binding.instance_id, 2))
                .bearer_auth("fixture-owner")
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        let warm_at = std::time::Instant::now();
        let result = client
            .get(&target)
            .bearer_auth("fixture-owner")
            .send()
            .await
            .unwrap();
        assert_eq!(
            result.status(),
            200,
            "the fresh disk thumbnail must be available after reopening the database while Stable is offline"
        );
        assert_eq!(result.headers()["cache-control"], "no-store");
        assert_eq!(result.bytes().await.unwrap(), original);
        println!("reopened thumbnail request: {:?}", warm_at.elapsed());

        let mut replacement = store.item("example").await.unwrap();
        replacement.summary = Some("Replacement".into());
        store
            .ingest_page("location-a", &[replacement], true, None, true)
            .await
            .unwrap();
        assert_eq!(
            client
                .get(&target)
                .bearer_auth("fixture-owner")
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        assert!(!file.exists());
        server.close().await.unwrap();
        store.close().await.unwrap();
    }
    #[tokio::test]
    async fn disk_capacity_and_expiry_survive_a_crash_and_idle_time() {
        use std::{
            fs::{File, FileTimes},
            os::unix::fs::PermissionsExt,
            time::SystemTime,
        };

        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("mail.sqlite3");
        let cache = directory.path().join("mail.sqlite3.previews");
        let previews = Previews::open(&db).await;
        let disk = previews.disk.as_ref().unwrap();
        let jpeg = Arc::new(render(pages(&["1 0 0"])).await.unwrap());
        let mut key = ScanKey {
            instance: uuid::Uuid::now_v7(),
            item: "example".into(),
            revision: 1,
        };
        disk.save(&key, jpeg.clone()).await;
        for revision in 2..=(disk::DISK_ENTRIES as i64 + 1) {
            key.revision = revision;
            disk.save(&key, jpeg.clone()).await;
        }
        let paths: Vec<_> = std::fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(paths.len(), disk::DISK_ENTRIES);
        assert_eq!(
            std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(
            paths
                .iter()
                .all(|path| path.metadata().unwrap().permissions().mode() & 0o777 == 0o600)
        );
        key.revision = 1;
        assert!(disk.load(&key).await.is_none());

        let age = |path: &Path, modified| {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(modified))
                .unwrap()
        };
        let expired_while_stopped = &paths[0];
        drop(previews);
        let deadline = SystemTime::now() + Duration::from_secs(1);
        let expired_while_idle = &paths[1];
        age(expired_while_idle, deadline - disk::DISK_TTL);
        age(expired_while_stopped, SystemTime::now() - disk::DISK_TTL);
        std::fs::write(cache.join(".pending"), &*jpeg).unwrap();
        let _restarted = Previews::open(&db).await;
        assert!(!expired_while_stopped.exists());
        assert!(!cache.join(".pending").exists());

        assert!(expired_while_idle.exists());
        let externally_aged = &paths[2];
        age(externally_aged, SystemTime::now() - disk::DISK_TTL);
        tokio::time::sleep(
            deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default(),
        )
        .await;
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(1), async {
            while expired_while_idle.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::pause();
        tokio::time::advance(disk::RECONCILE_INTERVAL).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(1), async {
            while externally_aged.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
}
