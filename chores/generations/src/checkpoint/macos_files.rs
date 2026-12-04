use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::ffi::{CString, c_int, c_void};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

type Attributes = BTreeMap<String, Vec<u8>>;
const XATTR_PREFIX: &str = "NUCLEUS.xattr.";
const ACL_TYPE_EXTENDED: c_int = 0x100;

unsafe extern "C" {
    fn acl_get_link_np(path: *const libc::c_char, kind: c_int) -> *mut c_void;
    fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_free(acl: *mut c_void) -> c_int;
}

fn path_name(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

pub fn check_access_metadata(path: &Path) -> Result<()> {
    let name = path_name(path)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::lstat(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("reading flags of {}", path.display()));
    }
    let flags = unsafe { stat.assume_init() }.st_flags;
    ensure!(flags == 0, "checkpoint cannot preserve BSD flags {flags:#x} on {}", path.display());
    let acl = unsafe { acl_get_link_np(name.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        ensure!(matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTSUP)),
            "cannot inspect ACL on {}: {error}", path.display());
        return Ok(());
    }
    let mut entry = std::ptr::null_mut();
    let result = unsafe { acl_get_entry(acl, 0, &mut entry) };
    unsafe { acl_free(acl) };
    // The Darwin API returns 0 when it found an entry.
    ensure!(result != 0, "checkpoint cannot preserve the ACL on {}", path.display());
    Ok(())
}

pub fn attributes(path: &Path) -> Result<Attributes> {
    let file = path_name(path)?;
    let opts = libc::XATTR_NOFOLLOW;
    let size = unsafe { libc::listxattr(file.as_ptr(), std::ptr::null_mut(), 0, opts) };
    if size < 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("listing attributes of {}", path.display()));
    }
    let mut out = Attributes::new();
    if size == 0 {
        return Ok(out);
    }
    let mut names = vec![0u8; size as usize];
    let size = unsafe { libc::listxattr(file.as_ptr(), names.as_mut_ptr().cast(), names.len(), opts) };
    ensure!(size >= 0, "cannot list attributes on {}: {}", path.display(), io::Error::last_os_error());
    for name in names[..size as usize].split(|byte| *byte == 0).filter(|s| !s.is_empty()) {
        // macOS assigns its own provenance to the newly created inode.
        if name == b"com.apple.provenance" {
            continue;
        }
        let key = std::str::from_utf8(name)?.to_owned();
        let name = CString::new(name)?;
        let size = unsafe { libc::getxattr(file.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, opts) };
        ensure!(size >= 0, "cannot inspect {key} on {}: {}", path.display(), io::Error::last_os_error());
        let mut value = vec![0u8; size as usize];
        let found = unsafe { libc::getxattr(file.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, opts) };
        ensure!(found == size, "cannot read stable {key} on {}", path.display());
        out.insert(key, value);
    }
    Ok(out)
}

pub fn set_attributes(path: &Path, expected: &Attributes) -> Result<()> {
    let current = attributes(path)?;
    if &current == expected {
        return Ok(());
    }
    let file = path_name(path)?;
    let md = fs::symlink_metadata(path)?;
    let mode = md.mode() & 0o7777;
    let restore_mode = !md.is_symlink() && mode & 0o200 == 0;
    if restore_mode {
        super::set_symlink_mode(path, mode | 0o200)?;
    }
    let apply = || -> Result<()> {
        for key in current.keys().filter(|key| !expected.contains_key(*key)) {
            let name = CString::new(key.as_str())?;
            let result = unsafe { libc::removexattr(file.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW) };
            ensure!(result == 0, "removing {key} from {}: {}", path.display(), io::Error::last_os_error());
        }
        for (key, value) in expected.iter().filter(|(key, value)| current.get(*key) != Some(*value)) {
            let name = CString::new(key.as_str())?;
            let result = unsafe {
                libc::setxattr(file.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, libc::XATTR_NOFOLLOW)
            };
            ensure!(result == 0, "restoring {key} on {}: {}", path.display(), io::Error::last_os_error());
        }
        Ok(())
    };
    let result = apply();
    if restore_mode {
        super::set_symlink_mode(path, mode)?;
    }
    result
}

pub fn append_attributes(tar: &mut tar::Builder<fs::File>, path: &Path) -> Result<()> {
    let attributes: BTreeMap<_, _> = attributes(path)?.into_iter()
        .map(|(key, value)| (format!("{XATTR_PREFIX}{}", hex::encode(key)), value))
        .collect();
    tar.append_pax_extensions(attributes.iter().map(|(key, value)| (key.as_str(), value.as_slice())))?;
    Ok(())
}

pub fn apply_archive_attributes(entry: &mut tar::Entry<'_, fs::File>, path: &Path) -> Result<()> {
    let mut expected = Attributes::new();
    if let Some(pax) = entry.pax_extensions()? {
        for key in pax {
            let key = key?;
            if let Some(name) = key.key()?.strip_prefix(XATTR_PREFIX) {
                expected.insert(String::from_utf8(hex::decode(name)?)?, key.value_bytes().to_vec());
            }
        }
    }
    set_attributes(path, &expected)
}

type Extent = (u64, u64);

fn sparse_extents(file: &fs::File, path: &Path, len: u64) -> Result<Vec<Extent>> {
    let size = i64::try_from(len)?;
    let mut offset = 0;
    let mut extents = Vec::new();
    while offset < size {
        let data = unsafe { libc::lseek(file.as_raw_fd(), offset, libc::SEEK_DATA) };
        if data == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return Err(error).with_context(|| format!("finding sparse extents in {}", path.display()));
        }
        let hole = unsafe { libc::lseek(file.as_raw_fd(), data, libc::SEEK_HOLE) };
        ensure!(offset <= data && data < hole && hole <= size, "invalid sparse extent in {}", path.display());
        extents.push((data as u64, (hole - data) as u64));
        offset = hole;
    }
    if offset < size {
        extents.push((len, 0));
    }
    Ok(extents)
}

fn is_sparse(md: &fs::Metadata) -> bool {
    md.is_file() && md.len() > md.blocks().saturating_mul(512)
}

fn last_data(extents: &[Extent]) -> u64 {
    extents.iter().rev().find_map(|(offset, len)| (*len != 0).then_some(offset + len)).unwrap_or(0)
}

pub fn copy_budget(path: &Path, md: &fs::Metadata) -> Result<u64> {
    let allocated = md.blocks().saturating_mul(512);
    if !is_sparse(md) {
        return Ok(allocated);
    }
    // APFS can allocate gaps between data writes. Reserve room for that
    // transient allocation until the recorded holes are punched again.
    let extents = sparse_extents(&fs::File::open(path)?, path, md.len())?;
    Ok(allocated.max(last_data(&extents)))
}

fn punch_gaps(path: &Path, extents: &[Extent]) -> Result<()> {
    let md = fs::symlink_metadata(path)?;
    let allocated = md.blocks().saturating_mul(512);
    let expected = extents.iter().map(|(_, len)| len).sum::<u64>();
    if allocated <= expected {
        return Ok(());
    }
    let mode = md.mode() & 0o7777;
    if mode & 0o200 == 0 {
        super::set_symlink_mode(path, mode | 0o200)?;
    }
    let result = (|| -> Result<()> {
        let file = fs::OpenOptions::new().write(true).open(path)?;
        let block = md.blksize();
        let mut end = 0u64;
        for &(offset, len) in extents {
            let hole_start = end.div_ceil(block) * block;
            let hole_end = offset / block * block;
            if hole_end > hole_start {
                let mut hole = unsafe { std::mem::zeroed::<libc::fpunchhole_t>() };
                hole.fp_offset = i64::try_from(hole_start)?;
                hole.fp_length = i64::try_from(hole_end - hole_start)?;
                if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole as *const _) } != 0 {
                    return Err(io::Error::last_os_error()).with_context(|| format!("restoring a sparse range of {}", path.display()));
                }
            }
            end = offset + len;
        }
        let times = [
            libc::timespec { tv_sec: md.atime(), tv_nsec: md.atime_nsec() },
            libc::timespec { tv_sec: md.mtime(), tv_nsec: md.mtime_nsec() },
        ];
        if unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("restoring the timestamps of {}", path.display()));
        }
        Ok(())
    })();
    if mode & 0o200 == 0 {
        super::set_symlink_mode(path, mode)?;
    }
    result
}

pub fn preserve_sparse_copy(source: &Path, dest: &Path, md: &fs::Metadata) -> Result<()> {
    if is_sparse(md) && fs::symlink_metadata(dest)?.blocks() > md.blocks() {
        let extents = sparse_extents(&fs::File::open(source)?, source, md.len())?;
        punch_gaps(dest, &extents)?;
    }
    Ok(())
}

fn archived_extents(archive: &mut fs::File, entry: &tar::Entry<'_, fs::File>) -> Result<Vec<Extent>> {
    let header = entry.header().as_gnu().context("sparse entry is missing its GNU header")?;
    let mut extents = Vec::new();
    let mut collect = |items: &[tar::GnuSparseHeader]| -> Result<()> {
        for item in items.iter().filter(|item| !item.is_empty()) {
            extents.push((item.offset()?, item.length()?));
        }
        Ok(())
    };
    collect(&header.sparse)?;
    let mut more = header.is_extended();
    archive.seek(SeekFrom::Start(entry.raw_header_position() + 512))?;
    while more {
        let mut ext = tar::GnuExtSparseHeader::new();
        archive.read_exact(ext.as_mut_bytes())?;
        collect(ext.sparse())?;
        more = ext.is_extended();
    }
    Ok(extents)
}

pub fn archive_budget(path: &Path) -> Result<u64> {
    let mut reader = fs::File::open(path)?;
    let mut bytes = reader.metadata()?.len();
    let mut archive = tar::Archive::new(fs::File::open(path)?);
    for entry in archive.entries_with_seek()? {
        let entry = entry?;
        if entry.header().entry_type().is_gnu_sparse() {
            let expanded = last_data(&archived_extents(&mut reader, &entry)?);
            bytes = bytes.saturating_add(expanded.saturating_sub(entry.header().entry_size()?));
        }
    }
    Ok(bytes)
}

pub fn restore_sparse(archive: &mut fs::File, entry: &tar::Entry<'_, fs::File>, path: &Path) -> Result<()> {
    if entry.header().entry_type().is_gnu_sparse() {
        punch_gaps(path, &archived_extents(archive, entry)?)?;
    }
    Ok(())
}

/// The tar crate's GNU sparse writer uses SEEK_HOLE on Linux only.
pub fn append_sparse(tar: &mut tar::Builder<fs::File>, path: &Path, name: &Path, md: &fs::Metadata) -> Result<bool> {
    if !is_sparse(md) {
        return Ok(false);
    }
    let mut file = fs::File::open(path)?;
    let extents = sparse_extents(&file, path, md.len())?;
    let stored = extents.iter().map(|(_, length)| length).sum::<u64>();
    let mut header = tar::Header::new_gnu();
    header.set_metadata(md);
    header.set_entry_type(tar::EntryType::GNUSparse);
    header.set_size(stored);
    let gnu = header.as_gnu_mut().unwrap();
    gnu.set_real_size(md.len());
    for (entry, (offset, length)) in gnu.sparse.iter_mut().zip(&extents) {
        entry.set_offset(*offset);
        entry.set_length(*length);
    }
    gnu.set_is_extended(extents.len() > gnu.sparse.len());
    tar.append_data(&mut header, name, io::empty())?;
    let mut remaining = extents.iter().skip(4).peekable();
    while remaining.peek().is_some() {
        let mut ext = tar::GnuExtSparseHeader::new();
        for entry in ext.sparse_mut() {
            let Some((offset, length)) = remaining.next() else { break };
            entry.set_offset(*offset);
            entry.set_length(*length);
        }
        ext.set_is_extended(remaining.peek().is_some());
        tar.get_mut().write_all(ext.as_bytes())?;
    }
    for (offset, length) in extents {
        if length != 0 {
            file.seek(SeekFrom::Start(offset))?;
            ensure!(io::copy(&mut (&mut file).take(length), tar.get_mut())? == length,
                "incomplete sparse extent in {}", path.display());
        }
    }
    let padding = ((512 - stored % 512) % 512) as usize;
    tar.get_mut().write_all(&[0; 512][..padding])?;
    Ok(true)
}
