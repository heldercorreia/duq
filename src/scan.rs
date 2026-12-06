use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use tokio::runtime::Builder;
use tokio::task::JoinSet;

use crate::cli::EntryFilter;

#[cfg(target_os = "macos")]
mod macos;

const MAX_DIRECTORY_WORKERS: usize = 24;
const DEFAULT_PARALLELISM: usize = 4;
const MIN_FILES_PER_BATCH: usize = 1024;

pub(crate) struct Entry {
    pub(crate) index: usize,
    pub(crate) name: OsString,
    pub(crate) kind: EntryKind,
    pub(crate) size: u128,
}

pub(crate) enum EntryKind {
    Directory,
    File,
    Symlink(PathBuf),
}

impl Entry {
    fn from_file(index: usize, path: &Path, metadata: Metadata) -> Option<Self> {
        let kind = if metadata.is_symlink() {
            EntryKind::Symlink(fs::read_link(path).unwrap_or_default())
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            return None;
        };

        Some(Self {
            index,
            name: path.file_name()?.to_os_string(),
            kind,
            size: u128::from(metadata.len()),
        })
    }
}

pub(crate) fn list(target: &Path, filter: EntryFilter) -> Result<Vec<Entry>, String> {
    let metadata = fs::symlink_metadata(target)
        .map_err(|_| format!("'{}' does not exist.", target.display()))?;
    if !metadata.is_dir() {
        return Ok(match filter {
            EntryFilter::Directories => Vec::new(),
            _ => Entry::from_file(0, target, metadata).into_iter().collect(),
        });
    }

    let contents = read_root(target, filter)
        .map_err(|error| format!("cannot open directory '{}': {error}", target.display()))?;
    // Filesystem calls can block, so allow two workers per available logical CPU.
    let workers = thread::available_parallelism()
        .map_or(DEFAULT_PARALLELISM, usize::from)
        .saturating_mul(2)
        .min(MAX_DIRECTORY_WORKERS);
    let runtime = Builder::new_current_thread()
        .max_blocking_threads(workers + 1)
        .build()
        .map_err(|error| format!("cannot start a scan: {error}"))?;

    let entries = if contents.directories.is_empty() && contents.files.len() > MIN_FILES_PER_BATCH {
        runtime.block_on(scan_file_batches(contents.files, workers))
    } else {
        runtime.block_on(scan_root(contents, workers))
    };
    entries.map_err(|error| format!("cannot scan directory '{}': {error}", target.display()))
}

#[derive(Default)]
struct RootContents {
    directories: Vec<(usize, PathBuf)>,
    files: Vec<(usize, PathBuf)>,
}

fn read_root(target: &Path, filter: EntryFilter) -> io::Result<RootContents> {
    let mut contents = RootContents::default();
    for (index, entry) in fs::read_dir(target)?.map_while(Result::ok).enumerate() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if filter != EntryFilter::Files && entry.metadata().is_ok_and(|meta| meta.is_dir()) {
                contents.directories.push((index, entry.path()));
            }
        } else if filter != EntryFilter::Directories && (kind.is_file() || kind.is_symlink()) {
            contents.files.push((index, entry.path()));
        }
    }
    Ok(contents)
}

async fn scan_root(contents: RootContents, worker_count: usize) -> io::Result<Vec<Entry>> {
    let files = tokio::task::spawn_blocking(move || read_root_files(contents.files));

    let mut entries = Vec::with_capacity(contents.directories.len());
    let mut pending = Vec::with_capacity(contents.directories.len());
    for (index, path) in contents.directories {
        let name = path.file_name().unwrap_or_default().to_os_string();
        pending.push(Directory {
            root: entries.len(),
            path,
        });
        entries.push(Entry {
            index,
            name,
            kind: EntryKind::Directory,
            size: 0,
        });
    }

    if !pending.is_empty() {
        let queue = Arc::new(DirectoryQueue {
            available: AtomicUsize::new(pending.len()),
            state: Mutex::new(QueueState {
                pending,
                active: 0,
                sizes: vec![0; entries.len()],
            }),
            ready: Condvar::new(),
            share_limit: 2 * worker_count,
        });
        let mut workers = JoinSet::new();
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            workers.spawn_blocking(move || {
                let mut local = VecDeque::new();
                #[cfg(target_os = "macos")]
                let mut buffer = macos::Buffer::new();
                while let Some(mut job) = queue.next() {
                    loop {
                        let path = &job.directory.path;
                        #[cfg(target_os = "macos")]
                        let size = {
                            let previous = local.len();
                            buffer.read_directory(path, &mut local).unwrap_or_else(|| {
                                local.truncate(previous);
                                read_directory(path, &mut local)
                            })
                        };
                        #[cfg(not(target_os = "macos"))]
                        let size = read_directory(path, &mut local);
                        job.size += size;

                        // Stay near the directory just read and share older paths.
                        let Some(child) = local.pop_back() else {
                            break;
                        };
                        job.share(&mut local);
                        job.directory.path = child;
                    }
                }
            });
        }
        while let Some(result) = workers.join_next().await {
            result?;
        }
        let state = queue.state.lock().expect("directory queue lock poisoned");
        for (entry, size) in entries.iter_mut().zip(&state.sizes) {
            entry.size = *size;
        }
    }

    entries.extend(files.await?);
    Ok(entries)
}

async fn scan_file_batches(
    mut files: Vec<(usize, PathBuf)>,
    worker_count: usize,
) -> io::Result<Vec<Entry>> {
    let batch_size = files.len().div_ceil(worker_count).max(MIN_FILES_PER_BATCH);
    let mut jobs = JoinSet::new();
    while files.len() > batch_size {
        let batch = files.split_off(files.len() - batch_size);
        jobs.spawn_blocking(move || read_root_files(batch));
    }
    jobs.spawn_blocking(move || read_root_files(files));

    let mut entries = Vec::new();
    while let Some(result) = jobs.join_next().await {
        entries.extend(result?);
    }
    Ok(entries)
}

fn read_root_files(files: Vec<(usize, PathBuf)>) -> Vec<Entry> {
    files
        .into_iter()
        .filter_map(|(index, path)| {
            let metadata = fs::symlink_metadata(&path).ok()?;
            Entry::from_file(index, &path, metadata)
        })
        .collect()
}

struct Directory {
    root: usize,
    path: PathBuf,
}

struct DirectoryQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
    available: AtomicUsize,
    share_limit: usize,
}

struct QueueState {
    pending: Vec<Directory>,
    active: usize,
    sizes: Vec<u128>,
}

impl DirectoryQueue {
    fn next(&self) -> Option<ActiveDirectory<'_>> {
        let state = self.state.lock().expect("directory queue lock poisoned");
        // An active scan can still discover more work when the queue is empty.
        let mut state = self
            .ready
            .wait_while(state, |state| state.pending.is_empty() && state.active > 0)
            .expect("directory queue lock poisoned");
        let directory = state.pending.pop()?;
        self.available.store(state.pending.len(), Ordering::Relaxed);
        state.active += 1;
        Some(ActiveDirectory {
            queue: self,
            directory,
            size: 0,
        })
    }
}

struct ActiveDirectory<'a> {
    queue: &'a DirectoryQueue,
    directory: Directory,
    size: u128,
}

impl ActiveDirectory<'_> {
    fn share(&self, local: &mut VecDeque<PathBuf>) {
        // The atomic count avoids locking while the other workers have plenty to do.
        // Recheck the capacity under the lock before publishing any paths.
        if local.is_empty()
            || self.queue.available.load(Ordering::Relaxed) >= self.queue.share_limit
        {
            return;
        }
        let mut state = self
            .queue
            .state
            .lock()
            .expect("directory queue lock poisoned");
        let was_empty = state.pending.is_empty();
        let spare = self.queue.share_limit.saturating_sub(state.pending.len());
        let count = local.len().div_ceil(2).min(spare);
        state
            .pending
            .extend(local.drain(..count).map(|path| Directory {
                root: self.directory.root,
                path,
            }));
        self.queue
            .available
            .store(state.pending.len(), Ordering::Relaxed);
        if was_empty {
            self.queue.ready.notify_all();
        }
    }
}

impl Drop for ActiveDirectory<'_> {
    fn drop(&mut self) {
        let mut state = self
            .queue
            .state
            .lock()
            .expect("directory queue lock poisoned");
        state.sizes[self.directory.root] += self.size;
        state.active -= 1;
        if state.active == 0 && state.pending.is_empty() {
            self.queue.ready.notify_all();
        }
    }
}

fn read_directory(path: &Path, directories: &mut VecDeque<PathBuf>) -> u128 {
    let mut size = 0;
    let Ok(entries) = fs::read_dir(path) else {
        return size;
    };

    for entry in entries.map_while(Result::ok) {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            directories.push_back(entry.path());
        } else {
            size += u128::from(metadata.len());
        }
    }
    size
}
