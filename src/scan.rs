use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use tokio::runtime::Builder;
use tokio::task::JoinSet;

use crate::cli::EntryFilter;

#[cfg(target_os = "macos")]
mod macos;

const MAX_DIRECTORY_WORKERS: usize = 24;
const DEFAULT_PARALLELISM: usize = 4;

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

    runtime
        .block_on(scan_root(contents, workers))
        .map_err(|error| format!("cannot scan directory '{}': {error}", target.display()))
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
    let files = tokio::task::spawn_blocking(move || {
        contents
            .files
            .into_iter()
            .filter_map(|(index, path)| {
                let metadata = fs::symlink_metadata(&path).ok()?;
                Entry::from_file(index, &path, metadata)
            })
            .collect::<Vec<_>>()
    });

    let mut entries = Vec::with_capacity(contents.directories.len());
    let mut pending = VecDeque::with_capacity(contents.directories.len());
    for (index, path) in contents.directories {
        let name = path.file_name().unwrap_or_default().to_os_string();
        pending.push_back(Directory {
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
            state: Mutex::new(QueueState {
                pending,
                active: 0,
                sizes: vec![0; entries.len()],
            }),
            ready: Condvar::new(),
        });
        let mut workers = JoinSet::new();
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            workers.spawn_blocking(move || {
                #[cfg(target_os = "macos")]
                let mut buffer = macos::Buffer::new();
                while let Some(mut job) = queue.next() {
                    let path = &job.directory.path;
                    let children = &mut job.children;
                    #[cfg(target_os = "macos")]
                    let size = buffer.read_directory(path, children).unwrap_or_else(|| {
                        children.clear();
                        read_directory(path, children)
                    });
                    #[cfg(not(target_os = "macos"))]
                    let size = read_directory(path, children);
                    job.size = size;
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

struct Directory {
    root: usize,
    path: PathBuf,
}

struct DirectoryQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

struct QueueState {
    pending: VecDeque<Directory>,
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
        let directory = state.pending.pop_front()?;
        state.active += 1;
        Some(ActiveDirectory {
            queue: self,
            directory,
            children: Vec::new(),
            size: 0,
        })
    }
}

struct ActiveDirectory<'a> {
    queue: &'a DirectoryQueue,
    directory: Directory,
    children: Vec<PathBuf>,
    size: u128,
}

impl Drop for ActiveDirectory<'_> {
    fn drop(&mut self) {
        // Publish children before marking the parent done, even as a worker unwinds.
        let mut state = self
            .queue
            .state
            .lock()
            .expect("directory queue lock poisoned");
        let was_empty = state.pending.is_empty();
        state
            .pending
            .extend(self.children.drain(..).map(|path| Directory {
                root: self.directory.root,
                path,
            }));
        state.sizes[self.directory.root] += self.size;
        state.active -= 1;
        if was_empty && (state.active == 0 || !state.pending.is_empty()) {
            self.queue.ready.notify_all();
        }
    }
}

fn read_directory(path: &Path, directories: &mut Vec<PathBuf>) -> u128 {
    let mut size = 0;
    let Ok(entries) = fs::read_dir(path) else {
        return size;
    };

    for entry in entries.map_while(Result::ok) {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            directories.push(entry.path());
        } else {
            size += u128::from(metadata.len());
        }
    }
    size
}
