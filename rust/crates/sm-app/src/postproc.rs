//! What happens to a finished recording: the move to `completed_dir` and
//! the user's `post_process_command`. Jobs wait in a queue and one worker
//! handles them one after the other, so large moves and remuxes never
//! compete for the disk and no bot ever waits for them.

use crate::hooks::{command_argv, Outside};
use crate::paths;
use parking_lot::Mutex;
use sm_core::config::{build_folder_name, AppConfig, SharedConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};

/// One finished recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileJob {
    pub file: PathBuf,
    /// Site name, e.g. "Chaturbate".
    pub site: String,
    pub slug: String,
    pub username: String,
}

pub struct PostProcessor {
    config: Arc<SharedConfig>,
    outside: Arc<dyn Outside>,
    tx: mpsc::UnboundedSender<FileJob>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<FileJob>>>,
    /// Jobs queued or running.
    pending: AtomicUsize,
    idle: Notify,
}

impl PostProcessor {
    pub fn new(config: Arc<SharedConfig>, outside: Arc<dyn Outside>) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self { config, outside, tx, rx: Mutex::new(Some(rx)), pending: AtomicUsize::new(0), idle: Notify::new() })
    }

    fn wanted(cfg: &AppConfig) -> bool {
        !cfg.completed_dir.as_os_str().is_empty() || !cfg.post_process_command.trim().is_empty()
    }

    /// Queue a finished recording. Returns at once; does nothing when
    /// neither `completed_dir` nor `post_process_command` is set.
    pub fn enqueue(self: &Arc<Self>, job: FileJob) {
        if !Self::wanted(&self.config.read()) {
            return;
        }
        let waiting = self.rx.lock().take();
        if let Some(mut rx) = waiting {
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                *self.rx.lock() = Some(rx);
                tracing::warn!("Post-processing skipped for {}: no runtime", job.file.display());
                return;
            };
            let me = self.clone();
            runtime.spawn(async move {
                while let Some(job) = rx.recv().await {
                    me.process(job).await;
                    if me.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
                        me.idle.notify_waiters();
                    }
                }
            });
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(job);
    }

    /// Jobs queued or running.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// Wait until the queue is empty.
    pub async fn drain(&self) {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.pending() == 0 {
                return;
            }
            idle.await;
        }
    }

    async fn process(&self, job: FileJob) {
        let cfg = self.config.get();
        let mut file = job.file.clone();

        if !cfg.completed_dir.as_os_str().is_empty() {
            let dest_dir = completed_folder(&cfg, &job);
            let source = file.clone();
            match tokio::task::spawn_blocking(move || move_recording(&source, &dest_dir)).await {
                Ok(Ok(moved)) => {
                    tracing::info!("Moved finished recording to {}", moved.display());
                    file = moved;
                }
                Ok(Err(e)) => tracing::error!("Cannot move {} to the completed folder: {e}", file.display()),
                Err(e) => tracing::error!("Moving {} failed: {e}", file.display()),
            }
        }

        let template = cfg.post_process_command.trim();
        if !template.is_empty() {
            let file_str = file.to_string_lossy().into_owned();
            let dir_str = file.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let argv = command_argv(
                template,
                &[("file", &file_str), ("site", &job.site), ("username", &job.username), ("dir", &dir_str)],
            );
            tracing::info!("Post-processing {}", file.display());
            match self.outside.run(&argv).await {
                Ok(()) => tracing::info!("Post-processing done: {}", file.display()),
                Err(e) => tracing::warn!("Post-processing of {} failed: {e}", file.display()),
            }
        }
    }
}

/// `<completed_dir>/<model folder>[/Mobile]` for a recording.
pub fn completed_folder(cfg: &AppConfig, job: &FileJob) -> PathBuf {
    let mut dir = cfg.completed_dir.join(build_folder_name(&cfg.folder_format, &job.username, &job.slug));
    let in_mobile = job.file.parent().and_then(Path::file_name).map(|n| n == "Mobile").unwrap_or(false);
    if in_mobile {
        dir.push("Mobile");
    }
    dir
}

/// Move a recording and the files that belong to it (same name, other
/// extension: contact sheet and the like) into `dest_dir`, never
/// overwriting. Returns the recording's new path.
pub fn move_recording(file: &Path, dest_dir: &Path) -> std::io::Result<PathBuf> {
    let name = file.file_name().ok_or_else(|| std::io::Error::other("no file name"))?;
    std::fs::create_dir_all(dest_dir)?;
    let target = paths::safe_dest_path(dest_dir, Path::new(name));
    move_file(file, &target)?;

    // Companions follow under the recording's (possibly new) name
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let new_stem = target.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(dir) = file.parent() {
        let prefix = format!("{stem}.");
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();
            if !p.is_file() || !fname.starts_with(&prefix) {
                continue;
            }
            let companion = dest_dir.join(format!("{new_stem}.{}", &fname[prefix.len()..]));
            if !companion.exists() {
                let _ = move_file(&p, &companion);
            }
        }
        // Leave no empty model folder behind (fails when not empty)
        let _ = std::fs::remove_dir(dir);
    }
    Ok(target)
}

/// Rename, or copy and delete when the target is on another volume.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    std::fs::remove_file(from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_and_companions_move_together() {
        let root = paths::test_dir("postmove");
        let src = root.join("downloads").join("alice [SC]");
        let dst = root.join("completed").join("alice [SC]");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("1.mkv"), b"video").unwrap();
        std::fs::write(src.join("1.jpg"), b"sheet").unwrap();
        std::fs::write(src.join("10.mkv"), b"other").unwrap();
        std::fs::write(dst.join("1.mkv"), b"already there").unwrap();

        // The name is taken: the recording and its sheet get the next number
        let moved = move_recording(&src.join("1.mkv"), &dst).unwrap();
        assert_eq!(moved, dst.join("2.mkv"));
        assert_eq!(std::fs::read(dst.join("2.mkv")).unwrap(), b"video");
        assert_eq!(std::fs::read(dst.join("2.jpg")).unwrap(), b"sheet");
        assert_eq!(std::fs::read(dst.join("1.mkv")).unwrap(), b"already there");
        assert!(src.join("10.mkv").exists(), "another recording is not touched");

        let moved = move_recording(&src.join("10.mkv"), &dst).unwrap();
        assert_eq!(moved, dst.join("10.mkv"));
        assert!(!src.exists(), "the emptied folder is removed");
        assert!(move_recording(&src.join("gone.mkv"), &dst).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn completed_folder_keeps_the_mobile_level() {
        let mut cfg = AppConfig::default();
        cfg.completed_dir = "X:/done".into();
        let mut job = FileJob {
            file: PathBuf::from("D:/dl/alice [SC]/1.mkv"),
            site: "StripChat".into(),
            slug: "SC".into(),
            username: "alice".into(),
        };
        assert_eq!(completed_folder(&cfg, &job), PathBuf::from("X:/done").join("alice [SC]"));
        job.file = PathBuf::from("D:/dl/alice [SC]/Mobile/1.mkv");
        assert_eq!(completed_folder(&cfg, &job), PathBuf::from("X:/done").join("alice [SC]").join("Mobile"));
    }
}
