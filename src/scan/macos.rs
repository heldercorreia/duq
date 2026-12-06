use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

// Darwin's sys/attr.h and sys/vnode.h.
const ATTR_CMN_ERROR: u32 = 0x20000000;
const VREG: u32 = 1;
const VDIR: u32 = 2;

#[repr(align(8))]
pub(super) struct Buffer([u8; 32 * 1024]);

impl Buffer {
    pub(super) fn new() -> Self {
        Self([0; 32 * 1024])
    }

    pub(super) fn read_directory(
        &mut self,
        path: &Path,
        children: &mut VecDeque<PathBuf>,
    ) -> Option<u128> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let mut attributes = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | ATTR_CMN_ERROR
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_OBJTYPE,
            volattr: 0,
            dirattr: 0,
            fileattr: libc::ATTR_FILE_DATALENGTH,
            forkattr: 0,
        };
        let mut size = 0;
        loop {
            // SAFETY: The directory owns the open descriptor. Both pointers refer to
            // live, writable values with the layout and buffer size required by Darwin.
            let count = unsafe {
                libc::getattrlistbulk(
                    directory.as_raw_fd(),
                    (&mut attributes as *mut libc::attrlist).cast(),
                    self.0.as_mut_ptr().cast(),
                    self.0.len(),
                    0,
                )
            };
            if count == 0 {
                return Some(size);
            }
            if count < 0 {
                return None;
            }

            let mut records = self.0.as_slice();
            for _ in 0..count {
                let length = u32::from_ne_bytes(field(records, 0)?) as usize;
                let (record, rest) = records.split_at_checked(length)?;
                size += u128::from(entry_size(record, path, children)?);
                records = rest;
            }
        }
    }
}

fn entry_size(record: &[u8], parent: &Path, children: &mut VecDeque<PathBuf>) -> Option<u64> {
    // Each group starts with its length and five masks of the returned attributes.
    let common = u32::from_ne_bytes(field(record, 4)?);
    let file = u32::from_ne_bytes(field(record, 16)?);
    let mut name_field = 24;
    let mut error = 0;
    if common & ATTR_CMN_ERROR != 0 {
        error = u32::from_ne_bytes(field(record, name_field)?);
        name_field += 4;
    }
    if common & libc::ATTR_CMN_NAME == 0 {
        return None;
    }

    let type_field = name_field + 8;
    let kind = if error == 0 && common & libc::ATTR_CMN_OBJTYPE != 0 {
        Some(u32::from_ne_bytes(field(record, type_field)?))
    } else {
        None
    };
    if kind == Some(VREG) && file & libc::ATTR_FILE_DATALENGTH != 0 {
        let bytes = i64::from_ne_bytes(field(record, type_field + 4)?);
        return u64::try_from(bytes).ok();
    }

    let name = entry_name(record, name_field)?;
    if name == "." || name == ".." {
        return Some(0);
    }
    let path = parent.join(name);
    if kind == Some(VDIR) {
        children.push_back(path);
        return Some(0);
    }

    // Use lstat for links, special files, and entries with missing attributes.
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => {
            children.push_back(path);
            Some(0)
        }
        Ok(metadata) => Some(metadata.len()),
        Err(_) => Some(0),
    }
}

fn entry_name(record: &[u8], name_field: usize) -> Option<&OsStr> {
    // The name offset is relative to the attrreference, and its length includes the NUL.
    let offset = i32::from_ne_bytes(field(record, name_field)?);
    let start = name_field.checked_add_signed(offset as isize)?;
    let length = u32::from_ne_bytes(field(record, name_field + 4)?) as usize;
    let name = record
        .get(start..start.checked_add(length)?)?
        .strip_suffix(b"\0")?;
    if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
        return None;
    }
    Some(OsStr::from_bytes(name))
}

fn field<const N: usize>(record: &[u8], offset: usize) -> Option<[u8; N]> {
    record.get(offset..offset + N)?.try_into().ok()
}
