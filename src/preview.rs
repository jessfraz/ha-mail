//! A bounded, process-local cache of first pages. Original PDFs never enter the cache.
use std::{
    collections::HashMap,
    future::Future,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use dropshot::{ClientErrorStatusCode, HttpError};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Mutex, OnceCell, Semaphore},
    time::Instant,
};

const CACHE_ENTRIES: usize = 32;
const TTL: Duration = Duration::from_secs(600);
const MAX_JPEG: u64 = 384 * 1024;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct ScanKey {
    pub instance: uuid::Uuid,
    pub item: String,
    pub revision: i64,
}

struct Entry {
    created: Instant,
    page: Arc<OnceCell<Result<Vec<u8>, Failure>>>,
}

#[derive(Clone, Copy)]
struct Failure {
    at: Instant,
    changed: bool,
}

impl Entry {
    fn expires(&self) -> Instant {
        match self.page.get() {
            Some(Err(failure)) => failure.at + Duration::from_secs(15),
            _ => self.created + TTL,
        }
    }
}

pub(crate) struct Previews {
    entries: Arc<Mutex<HashMap<ScanKey, Entry>>>,
    expiry: OnceLock<tokio::task::JoinHandle<()>>,
    workers: Semaphore,
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            expiry: OnceLock::new(),
            workers: Semaphore::new(2),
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
    fn start_expiry(&self) {
        // One timer per mailbox. It holds no cache ownership while asleep,
        // and expires private images even if the dashboard never reopens.
        self.expiry.get_or_init(|| {
            let entries = Arc::downgrade(&self.entries);
            tokio::spawn(async move {
                let mut next = Instant::now() + TTL;
                loop {
                    tokio::time::sleep_until(next).await;
                    let Some(entries) = entries.upgrade() else {
                        return;
                    };
                    let mut entries = entries.lock().await;
                    let now = Instant::now();
                    entries.retain(|_, entry| entry.expires() > now);
                    next = entries
                        .values()
                        .map(Entry::expires)
                        .min()
                        .unwrap_or(now + TTL);
                }
            })
        });
    }

    pub(crate) async fn get<F, Fut>(&self, key: ScanKey, document: F) -> Result<Vec<u8>, HttpError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, HttpError>>,
    {
        self.start_expiry();
        let page = {
            let mut entries = self.entries.lock().await;
            entries.retain(|_, entry| entry.expires() > Instant::now());
            if !entries.contains_key(&key) && entries.len() >= CACHE_ENTRIES {
                // Active fills are shared by every waiter and must not be evicted.
                let oldest = entries
                    .iter()
                    .filter(|(_, e)| Arc::strong_count(&e.page) == 1)
                    .min_by_key(|(_, e)| e.created)
                    .map(|(key, _)| key.clone())
                    .ok_or_else(unavailable)?;
                entries.remove(&oldest);
            }
            entries
                .entry(key)
                .or_insert_with(|| Entry {
                    created: Instant::now(),
                    page: Arc::default(),
                })
                .page
                .clone()
        };
        let result = page
            .get_or_init(|| async {
                let failure = |changed| Failure {
                    at: Instant::now(),
                    changed,
                };
                let _permit = self.workers.acquire().await.map_err(|_| failure(false))?;
                let pdf = document()
                    .await
                    .map_err(|error| failure(error.status_code.as_u16() == 409))?;
                render(pdf).await.map_err(|_| failure(false))
            })
            .await;
        match result {
            Ok(bytes) => Ok(bytes.clone()),
            Err(error) if error.changed => Err(HttpError::for_client_error(
                Some("scan_changed".into()),
                ClientErrorStatusCode::CONFLICT,
                "scan_changed".into(),
            )),
            Err(_) => Err(unavailable()),
        }
    }
}

fn unavailable() -> HttpError {
    HttpError::for_unavail(None, "preview_unavailable".into())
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
        if !status.success()
            || bytes.len() as u64 > MAX_JPEG
            || !bytes.starts_with(&[0xff, 0xd8, 0xff])
        {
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
        let previews = Previews::default();
        let reads = AtomicUsize::new(0);
        let load = || async {
            reads.fetch_add(1, Ordering::SeqCst);
            Ok(pages(&["1 0 0", "0 0 1"]))
        };
        let (first, second) = tokio::join!(
            previews.get(key.clone(), load),
            previews.get(key.clone(), load)
        );
        let first = first.unwrap();
        assert_eq!(first, second.unwrap());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(first, render(pages(&["1 0 0"])).await.unwrap());
        assert_ne!(first, render(pages(&["0 0 1"])).await.unwrap());
        previews
            .get(
                ScanKey {
                    revision: 2,
                    ..key.clone()
                },
                load,
            )
            .await
            .unwrap();
        previews
            .get(
                ScanKey {
                    instance: uuid::Uuid::now_v7(),
                    ..key
                },
                load,
            )
            .await
            .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        assert!(render(b"not a PDF".to_vec()).await.is_err());

        tokio::time::pause();
        tokio::time::advance(TTL + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(previews.entries.lock().await.is_empty());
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
            Err(unavailable())
        };
        let (first, second) = tokio::join!(
            previews.get(key.clone(), unavailable_document),
            previews.get(key.clone(), unavailable_document)
        );
        assert!(first.is_err() && second.is_err());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(16)).await;
        assert!(previews.get(key, unavailable_document).await.is_err());
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }
}
