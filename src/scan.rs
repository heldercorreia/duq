use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use tokio::runtime::Builder;
use tokio::task::{self, JoinError, JoinSet};

use crate::cli::EntryFilter;

// Bound the number of open directory streams and concurrent metadata calls.
const IO_THREADS: usize = 16;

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
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(IO_THREADS)
        .build()
        .map_err(|error| format!("cannot start a scan: {error}"))?;

    runtime
        .block_on(scan_root(contents))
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

async fn scan_root(contents: RootContents) -> io::Result<Vec<Entry>> {
    let files = task::spawn(read_root_files(contents.files));
    let mut directories = JoinSet::new();
    for (index, path) in contents.directories {
        directories.spawn(async move {
            let name = path.file_name().unwrap_or_default().to_os_string();
            let size = directory_size(path).await?;
            Ok::<_, io::Error>(Entry {
                index,
                name,
                kind: EntryKind::Directory,
                size,
            })
        });
    }

    let mut entries = files.await??;
    while let Some(result) = directories.join_next().await {
        entries.push(result??);
    }

    Ok(entries)
}

async fn read_root_files(files: Vec<(usize, PathBuf)>) -> Result<Vec<Entry>, JoinError> {
    task::spawn_blocking(move || {
        files
            .into_iter()
            .filter_map(|(index, path)| {
                let metadata = fs::symlink_metadata(&path).ok()?;
                Entry::from_file(index, &path, metadata)
            })
            .collect()
    })
    .await
}

// Keep the spawn outside the recursive future so the compiler can prove it is Send.
fn spawn_directory(tasks: &mut JoinSet<io::Result<u128>>, path: PathBuf) {
    tasks.spawn(directory_size(path));
}

async fn directory_size(path: PathBuf) -> io::Result<u128> {
    // Batch metadata reads and close the directory stream before awaiting any children.
    let (mut size, directories) = task::spawn_blocking(move || read_directory(&path)).await?;
    if directories.is_empty() {
        return Ok(size);
    }

    let mut children = JoinSet::new();
    for path in directories {
        spawn_directory(&mut children, path);
    }
    while let Some(result) = children.join_next().await {
        size += result??;
    }
    Ok(size)
}

fn read_directory(path: &Path) -> (u128, Vec<PathBuf>) {
    let mut size = 0;
    let mut directories = Vec::new();
    let Ok(entries) = fs::read_dir(path) else {
        return (size, directories);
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
    (size, directories)
}
