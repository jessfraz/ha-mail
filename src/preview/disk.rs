use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use crate::preview::{MAX_JPEG, ScanKey, valid_jpeg};

pub(super) const DISK_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub(super) const DISK_ENTRIES: usize = 512;
pub(super) const RECONCILE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const DISK_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Image {
    written: SystemTime,
    len: u64,
}

#[derive(Clone)]
pub(super) struct Disk(Arc<Mutex<Option<Directory>>>);

struct Directory {
    path: PathBuf,
    reconcile_at: tokio::time::Instant,
    images: Option<HashMap<String, Image>>,
}

impl Disk {
    pub(super) fn beside(database: &Path) -> Self {
        let mut path = database.as_os_str().to_os_string();
        path.push(".previews");
        Self(Arc::new(Mutex::new(Some(Directory {
            path: path.into(),
            reconcile_at: tokio::time::Instant::now(),
            images: None,
        }))))
    }

    pub(super) async fn prune(&self) {
        let now = tokio::time::Instant::now();
        self.run(move |directory| directory.prune(now)).await;
    }

    pub(super) async fn load(&self, key: &ScanKey) -> Option<(Vec<u8>, Duration)> {
        let name = filename(key);
        self.run(move |directory| {
            let path = directory.path.join(&name);
            let Some((_, remaining)) = directory.check(&name)? else {
                return Ok(None);
            };
            let mut bytes = Vec::new();
            File::open(&path)?
                .take(MAX_JPEG + 1)
                .read_to_end(&mut bytes)?;
            if valid_jpeg(&bytes) {
                Ok(Some((bytes, remaining)))
            } else {
                directory.remove(&name)?;
                Ok(None)
            }
        })
        .await
        .flatten()
    }

    pub(super) async fn contains(&self, key: &ScanKey) -> bool {
        let name = filename(key);
        self.run(move |directory| Ok(directory.check(&name)?.is_some()))
            .await
            .unwrap_or(false)
    }

    pub(super) async fn save(&self, key: &ScanKey, image: Arc<Vec<u8>>) {
        if !valid_jpeg(&image) {
            return;
        }
        let name = filename(key);
        self.run(move |directory| {
            // Reserve room for the complete atomic write, including its
            // temporary file, using the index from startup or the last sweep.
            directory.remove(&name)?;
            directory.make_room(1, image.len() as u64)?;
            let pending = directory.path.join(".pending");
            let result = (|| {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&pending)?;
                file.write_all(&image)?;
                let entry = Image {
                    written: file.metadata()?.modified()?,
                    len: image.len() as u64,
                };
                fs::rename(&pending, directory.path.join(&name))?;
                if let Some(images) = &mut directory.images {
                    images.insert(name, entry);
                }
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(pending);
            }
            result
        })
        .await;
    }

    pub(super) async fn remove(&self, key: &ScanKey) {
        let name = filename(key);
        self.run(move |directory| directory.remove(&name)).await;
    }

    pub(super) async fn close(&self) {
        // A blocking save cannot be cancelled mid-write. Drain it before the
        // database lock is released.
        let directory = self.0.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut directory) = directory.lock() {
                *directory = None;
            }
        })
        .await;
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Directory) -> io::Result<T> + Send + 'static,
    ) -> Option<T> {
        let directory = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut locked = directory.lock().ok()?;
            let directory = locked.as_mut()?;
            let result = DirBuilder::new().mode(0o700).create(&directory.path);
            if result.is_err_and(|error| error.kind() != io::ErrorKind::AlreadyExists) {
                return None;
            }
            let metadata = fs::symlink_metadata(&directory.path).ok()?;
            if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
                return None;
            }
            operation(directory).ok()
        })
        .await
        .ok()
        .flatten()
    }
}

impl Directory {
    fn check(&mut self, name: &str) -> io::Result<Option<(Image, Duration)>> {
        let image = fresh(&self.path.join(name));
        if image.is_none() {
            self.remove(name)?;
        }
        Ok(image)
    }

    fn prune(&mut self, now: tokio::time::Instant) -> io::Result<()> {
        let Some(images) = self.images.as_mut().filter(|_| now < self.reconcile_at) else {
            self.refresh()?;
            self.reconcile_at = now + RECONCILE_INTERVAL;
            return Ok(());
        };
        let now = SystemTime::now();
        // This process owns cache writes. Only entries whose recorded expiry
        // has arrived need filesystem I/O between full reconciliations.
        let due: Vec<_> = images
            .iter()
            .filter(|(_, image)| {
                !now.duration_since(image.written)
                    .is_ok_and(|age| age < DISK_TTL)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in due {
            let path = self.path.join(&name);
            if let Some((image, _)) = fresh(&path) {
                images.insert(name, image);
            } else {
                unlink(&path)?;
                images.remove(&name);
            }
        }
        Ok(())
    }

    fn refresh(&mut self) -> io::Result<()> {
        self.images = None;
        let mut images = HashMap::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".pending" {
                fs::remove_file(entry.path())?;
                continue;
            }
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.strip_suffix(".jpg").is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                continue;
            }
            if let Some((image, _)) = fresh(&entry.path()) {
                images.insert(name.to_owned(), image);
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        self.images = Some(images);
        self.make_room(0, 0)
    }

    fn make_room(&mut self, slots: usize, bytes: u64) -> io::Result<()> {
        let images = self
            .images
            .as_mut()
            .ok_or_else(|| io::Error::other("cache unavailable"))?;
        let mut used = images.values().map(|image| image.len).sum::<u64>();
        while images.len() + slots > DISK_ENTRIES || used + bytes > DISK_BYTES {
            let Some((name, image)) = images
                .iter()
                .min_by_key(|(name, image)| (image.written, *name))
            else {
                return Err(io::Error::other("cache capacity unavailable"));
            };
            unlink(&self.path.join(name))?;
            used -= image.len;
            let oldest = name.clone();
            images.remove(&oldest);
        }
        Ok(())
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        unlink(&self.path.join(name))?;
        if let Some(images) = &mut self.images {
            images.remove(name);
        }
        Ok(())
    }
}

fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn filename(key: &ScanKey) -> String {
    use std::fmt::Write as _;
    let mut hash = Sha256::new();
    hash.update(key.instance.as_bytes());
    hash.update(key.revision.to_be_bytes());
    hash.update(key.item.as_bytes());
    let mut name = String::with_capacity(68);
    for byte in hash.finalize() {
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(".jpg");
    name
}

fn fresh(path: &Path) -> Option<(Image, Duration)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file()
        || metadata.len() > MAX_JPEG
        || metadata.len() < 5
        || metadata.permissions().mode() & 0o077 != 0
    {
        return None;
    }
    let written = metadata.modified().ok()?;
    let age = written.elapsed().ok()?;
    let remaining = DISK_TTL.checked_sub(age).filter(|left| !left.is_zero())?;
    Some((
        Image {
            written,
            len: metadata.len(),
        },
        remaining,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn presence_check_removes_expired_thumbnail_before_the_next_sweep() {
        let directory = tempfile::tempdir().unwrap();
        let disk = Disk::beside(&directory.path().join("mail.sqlite3"));
        disk.prune().await;
        let key = ScanKey {
            instance: uuid::Uuid::now_v7(),
            item: "example".into(),
            revision: 1,
        };
        disk.save(&key, Arc::new(vec![0xff, 0xd8, 0xff, 0xff, 0xd9]))
            .await;
        let file = directory
            .path()
            .join("mail.sqlite3.previews")
            .join(filename(&key));
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(SystemTime::now() - DISK_TTL))
            .unwrap();
        assert!(!disk.contains(&key).await);
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn byte_limit_evicts_before_the_file_count_limit() {
        let directory = tempfile::tempdir().unwrap();
        let disk = Disk::beside(&directory.path().join("mail.sqlite3"));
        disk.prune().await;
        // Maximum permitted JPEG buffer with the exact marker envelope. This
        // exercises the file accounting and writer, not the renderer.
        let mut image = vec![0_u8; MAX_JPEG as usize];
        image[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
        image[MAX_JPEG as usize - 2..].copy_from_slice(&[0xff, 0xd9]);
        let image = Arc::new(image);
        let count = DISK_BYTES / MAX_JPEG;
        let mut key = ScanKey {
            instance: uuid::Uuid::now_v7(),
            item: "example".into(),
            revision: 1,
        };
        for revision in 1..=count + 2 {
            key.revision = revision as i64;
            disk.save(&key, image.clone()).await;
        }
        let paths: Vec<_> = fs::read_dir(directory.path().join("mail.sqlite3.previews"))
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .collect();
        assert_eq!(paths.len() as u64, count);
        assert!(paths.iter().sum::<u64>() <= DISK_BYTES);
        assert!(disk.contains(&key).await);
    }
}
