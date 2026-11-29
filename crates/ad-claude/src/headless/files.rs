//! One file per session, written on a thread of its own in the order asked, so that a
//! removed session's file is not written again after it is deleted.

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use tokio::sync::oneshot;

use crate::store::write_atomic;

enum Job {
    Write(PathBuf, Vec<u8>),
    Remove(PathBuf),
    Done(oneshot::Sender<()>),
}

pub(super) struct Files {
    jobs: mpsc::Sender<Job>,
}

impl Files {
    pub fn new() -> std::io::Result<Files> {
        let (jobs, waiting) = mpsc::channel::<Job>();
        thread::Builder::new()
            .name("claude-runs-save".into())
            .spawn(move || {
                while let Ok(job) = waiting.recv() {
                    match job {
                        Job::Write(file, content) => {
                            if let Err(error) = write_atomic(&file, &content) {
                                tracing::warn!("cannot save a Claude Code session: {error}");
                            }
                        }
                        Job::Remove(file) => {
                            if let Err(error) = std::fs::remove_file(&file)
                                && error.kind() != std::io::ErrorKind::NotFound
                            {
                                tracing::warn!("cannot delete a Claude Code session: {error}");
                            }
                        }
                        Job::Done(reply) => {
                            let _ = reply.send(());
                        }
                    }
                }
            })?;
        Ok(Files { jobs })
    }

    pub fn write(&self, file: PathBuf, content: Vec<u8>) {
        let _ = self.jobs.send(Job::Write(file, content));
    }

    pub fn remove(&self, file: PathBuf) {
        let _ = self.jobs.send(Job::Remove(file));
    }

    /// Resolves once what was asked before is done.
    pub fn flushed(&self) -> oneshot::Receiver<()> {
        let (reply, done) = oneshot::channel();
        let _ = self.jobs.send(Job::Done(reply));
        done
    }
}
