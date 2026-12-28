//! Shared filesystem helpers used by both direct and overlay backends.
//!
//! These helpers keep low-level host filesystem behavior in one place so the
//! backend modules can focus on mount semantics rather than repeating the same
//! byte decoding, stat conversion, and quota bookkeeping logic.

use std::{
    io::{Error as IoError, ErrorKind, Read, Seek, SeekFrom, Write},
    time::{Duration, Instant, SystemTime},
};

#[cfg(unix)]
use cap_std::fs::OpenOptionsExt;
use cap_std::{
    fs::{Dir, File, Metadata, OpenOptions, ReadDir},
    time::SystemTime as CapSystemTime,
};
use monty_types::{MontyObject, UnicodeErrorData, dir_stat, file_stat, scan::EntryInfo, utf8_error_reason};
#[cfg(unix)]
use rustix::fs::OFlags;

use super::error::MountError;

/// Conservative per-item charge for transient listing bookkeeping: string
/// headers, container slots, and dedup-set entries. Variable-size name and
/// path bytes are charged separately.
pub(super) const LISTING_ENTRY_MEMORY_USAGE: u64 = 128;

/// Saturating `usize` → `u64` conversion for memory bookkeeping arithmetic.
pub(super) fn as_u64(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// Memory still available to one operation, plus the configured per-mount
/// limit for error reporting.
///
/// `available` is what enforcement compares against (the limit minus any
/// already-retained overlay data); `limit` only feeds the `MemoryError`
/// message so users see the configured value, not the residual.
#[derive(Clone, Copy)]
pub(super) struct MemoryBudget {
    /// Bytes still available before the mount's limit is exceeded.
    pub available: u64,
    /// The configured per-mount limit, reported in errors.
    pub limit: u64,
}

impl MemoryBudget {
    /// Budget for a mount with nothing retained (direct read-only/read-write modes).
    pub fn full(limit: u64) -> Self {
        Self {
            available: limit,
            limit,
        }
    }

    /// Errors if `bytes` exceeds the available budget.
    pub fn check(self, bytes: u64) -> Result<(), MountError> {
        if bytes > self.available {
            Err(MountError::MemoryUsageLimitExceeded(self.limit))
        } else {
            Ok(())
        }
    }

    /// Returns the budget with `bytes` fewer available, erroring if `bytes`
    /// exceeds what is available.
    pub fn shrink(self, bytes: u64) -> Result<Self, MountError> {
        match self.available.checked_sub(bytes) {
            Some(available) => Ok(Self { available, ..self }),
            None => Err(MountError::MemoryUsageLimitExceeded(self.limit)),
        }
    }

    /// Halves the available budget, for a listing phase that must leave room
    /// for a similarly-sized result phase built from it.
    pub fn halved(self) -> Self {
        Self {
            available: self.available / 2,
            ..self
        }
    }
}

/// When the OS call being serviced must give up, if its host set a time limit.
///
/// Work whose length sandbox code controls (a scan, a directory rename) polls
/// it, since that work runs outside every execution limit. A stalled syscall
/// cannot poll, so hosts that can abandon a call keep a timer of their own.
#[derive(Debug, Clone, Copy)]
pub(super) struct Deadline(Option<Instant>);

impl Deadline {
    /// Steps between clock reads in [`Self::check_every`]: a step is a few
    /// microseconds at most, so the overrun stays well under a millisecond.
    const POLL_INTERVAL: usize = 64;

    /// The deadline `limit` from now; `None` never expires.
    pub fn after(limit: Option<Duration>) -> Self {
        Self(limit.and_then(|limit| Instant::now().checked_add(limit)))
    }

    /// Errors once the deadline has passed.
    pub fn check(self) -> Result<(), MountError> {
        match self.0 {
            Some(deadline) if Instant::now() >= deadline => Err(MountError::TimeLimitExceeded),
            _ => Ok(()),
        }
    }

    /// [`Self::check`] on the first of every [`Self::POLL_INTERVAL`] steps of a
    /// loop, where `step` counts from zero.
    pub fn check_every(self, step: usize) -> Result<(), MountError> {
        if step.is_multiple_of(Self::POLL_INTERVAL) {
            self.check()
        } else {
            Ok(())
        }
    }
}

/// Per-call mount context shared by the filesystem backends.
///
/// The context carries mount identity and resource limits so the backends do
/// not need long parameter lists or ad hoc state threading.
pub(super) struct MountContext<'a> {
    /// Virtual mount prefix such as `"/mnt/data"`.
    pub mount_virtual: &'a str,
    /// Descriptor for the mounted directory — the sandbox boundary. Every
    /// operation resolves relative to this, so no path can leave the mount and
    /// no concurrent rename can redirect one.
    pub mount_dir: &'a Dir,
    /// Cumulative bytes written through this mount.
    pub write_bytes_used: &'a mut u64,
    /// Optional cumulative write cap for the mount.
    pub write_bytes_limit: Option<u64>,
    /// Aggregate budget for retained overlay data and transient results.
    pub memory_usage_limit: u64,
    /// When the call being serviced must give up.
    pub deadline: Deadline,
}

/// Reads a file as UTF-8 text, preserving `UnicodeDecodeError` semantics.
///
/// Directory-read errors differ across platforms, so the target is checked
/// explicitly before reading.
pub(super) fn host_read_text(
    dir: &Dir,
    rel: &str,
    vpath: &str,
    budget: MemoryBudget,
) -> Result<MontyObject, MountError> {
    let bytes = read_file_limited(dir, rel, vpath, budget)?;
    let content = bytes_to_utf8(bytes)?;
    Ok(MontyObject::string(content))
}

/// Reads a file as raw bytes.
///
/// Directory-read errors differ across platforms, so the target is checked
/// explicitly before reading.
pub(super) fn host_read_bytes(
    dir: &Dir,
    rel: &str,
    vpath: &str,
    budget: MemoryBudget,
) -> Result<MontyObject, MountError> {
    Ok(MontyObject::bytes(read_file_limited(dir, rel, vpath, budget)?))
}

/// Reads at most `budget + 1` bytes so an oversized file is rejected before it
/// can create an unbounded host allocation. The extra byte distinguishes a
/// file exactly at the limit from one that is larger without trusting metadata.
///
/// Metadata only serves the fast path: rejecting an obviously oversized file
/// with one `stat`, and pre-sizing the buffer (capped by the budget) to avoid
/// `read_to_end`'s doubling reallocations. Enforcement is always the byte
/// count actually read, so lying or racing metadata cannot evade the limit.
pub(super) fn read_file_limited(
    dir: &Dir,
    rel: &str,
    vpath: &str,
    budget: MemoryBudget,
) -> Result<Vec<u8>, MountError> {
    reject_non_regular(dir, rel, vpath)?;
    let file = open_regular(dir, rel, vpath, OpenOptions::new().read(true))?;
    let meta_len = file.metadata().map_err(|err| map_io(err, vpath))?.len();
    budget.check(meta_len)?;
    // The check above bounds `meta_len` by the budget, so this pre-allocation
    // can never exceed the limit being enforced.
    let mut content = Vec::with_capacity(usize::try_from(meta_len).unwrap_or(0));
    file.take(budget.available.saturating_add(1))
        .read_to_end(&mut content)
        .map_err(|err| map_io(err, vpath))?;
    budget.check(as_u64(content.len()))?;
    Ok(content)
}

/// Writes text to a file and returns the number of characters written.
///
/// On Windows, `fs::write()` on a directory returns `PermissionDenied` instead of
/// `IsADirectory`, so we check explicitly before writing.
pub(super) fn host_write_text(dir: &Dir, rel: &str, content: &str, vpath: &str) -> Result<MontyObject, MountError> {
    write_bytes_to_file(dir, rel, content.as_bytes(), vpath)?;
    Ok(MontyObject::int(
        i64::try_from(content.chars().count()).unwrap_or(i64::MAX),
    ))
}

/// Writes bytes to a file and returns the number of bytes written.
///
/// On Windows, `fs::write()` on a directory returns `PermissionDenied` instead of
/// `IsADirectory`, so we check explicitly before writing.
pub(super) fn host_write_bytes(dir: &Dir, rel: &str, content: &[u8], vpath: &str) -> Result<MontyObject, MountError> {
    write_bytes_to_file(dir, rel, content, vpath)?;
    Ok(MontyObject::int(i64::try_from(content.len()).unwrap_or(i64::MAX)))
}

/// Truncates `rel` and writes `content` through the mount descriptor.
fn write_bytes_to_file(dir: &Dir, rel: &str, content: &[u8], vpath: &str) -> Result<(), MountError> {
    let mut file = open_for_write(dir, rel, false, vpath)?;
    file.write_all(content).map_err(|err| map_io(err, vpath))
}

/// Requests the required read/write access in the same open that truncates or creates the file.
pub(super) fn open_for_write(dir: &Dir, rel: &str, readable: bool, vpath: &str) -> Result<File, MountError> {
    reject_non_regular(dir, rel, vpath)?;
    open_regular(
        dir,
        rel,
        vpath,
        OpenOptions::new()
            .read(readable)
            .write(true)
            .create(true)
            .truncate(true),
    )
}

/// Appends text to a file and returns the number of characters written.
///
/// The host file is opened only for the duration of this call, preserving the
/// sandbox invariant that Monty never keeps native file handles alive.
pub(super) fn host_append_text(dir: &Dir, rel: &str, content: &str, vpath: &str) -> Result<MontyObject, MountError> {
    append_bytes_to_file(dir, rel, content.as_bytes(), vpath)?;
    Ok(MontyObject::int(
        i64::try_from(content.chars().count()).unwrap_or(i64::MAX),
    ))
}

/// Appends bytes to a file and returns the number of bytes written.
///
/// This is the binary counterpart of [`host_append_text`].
pub(super) fn host_append_bytes(dir: &Dir, rel: &str, content: &[u8], vpath: &str) -> Result<MontyObject, MountError> {
    append_bytes_to_file(dir, rel, content, vpath)?;
    Ok(MontyObject::int(i64::try_from(content.len()).unwrap_or(i64::MAX)))
}

/// Opens `rel` in append mode, writes all bytes, and closes it before returning.
fn append_bytes_to_file(dir: &Dir, rel: &str, content: &[u8], vpath: &str) -> Result<(), MountError> {
    reject_non_regular(dir, rel, vpath)?;
    let mut file = open_regular(dir, rel, vpath, OpenOptions::new().create(true).append(true))?;
    file.write_all(content).map_err(|err| map_io(err, vpath))
}

/// Rejects a non-empty positional write that starts past the current end of the file.
///
/// A gap would let one byte from the sandbox grow a host file, or an overlay buffer, by the whole
/// offset; refusing it keeps file growth bounded by the bytes the sandbox actually sent.
pub(super) fn reject_write_past_eof(offset: u64, length: u64, count: usize) -> Result<(), MountError> {
    if count > 0 && offset > length {
        Err(MountError::InvalidArgument(
            "write offset is past the end of the file".to_owned(),
        ))
    } else {
        Ok(())
    }
}

/// Uses one confined handle for the length check, seek, and overwrite.
pub(super) fn host_write_bytes_at(
    ctx: &mut MountContext<'_>,
    rel: &str,
    offset: u64,
    content: &[u8],
    vpath: &str,
) -> Result<MontyObject, MountError> {
    reject_non_regular(ctx.mount_dir, rel, vpath)?;
    let mut file = open_regular(ctx.mount_dir, rel, vpath, OpenOptions::new().write(true))?;
    let length = file.metadata().map_err(|err| map_io(err, vpath))?.len();
    reject_write_past_eof(offset, length, content.len())?;
    let charge = content.len();
    check_write_limit(charge, ctx)?;
    if !content.is_empty() {
        file.seek(SeekFrom::Start(offset)).map_err(|err| map_io(err, vpath))?;
        write_with_charge(&mut file, content, charge, ctx, vpath)?;
    }
    Ok(MontyObject::int(i64::try_from(content.len()).unwrap_or(i64::MAX)))
}

/// Retains the full reservation if a write fails after mutating a prefix.
fn write_with_charge(
    file: &mut impl Write,
    content: &[u8],
    charge: usize,
    ctx: &mut MountContext<'_>,
    vpath: &str,
) -> Result<(), MountError> {
    commit_write_bytes(charge, ctx);
    file.write_all(content).map_err(|err| map_io(err, vpath))
}

/// Opens `rel` and rejects it unless the *handle* is a regular file — the
/// authoritative special-file guard, since a handle is bound to one inode and
/// cannot be raced the way [`reject_non_regular`]'s path check can.
fn open_regular(dir: &Dir, rel: &str, vpath: &str, options: &mut OpenOptions) -> Result<File, MountError> {
    let file = dir
        .open_with(rel, non_blocking(options))
        .map_err(|err| map_io(err, vpath))?;
    let metadata = file.metadata().map_err(|err| map_io(err, vpath))?;
    if metadata.is_file() {
        Ok(file)
    } else if metadata.is_dir() {
        Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
    } else {
        Err(MountError::io_err(
            ErrorKind::PermissionDenied,
            "Permission denied",
            vpath,
        ))
    }
}

/// Adds `O_NONBLOCK` so opening a FIFO returns instead of waiting for a peer,
/// which is what lets the guard above run after the open. No-op on regular files.
#[cfg(unix)]
fn non_blocking(options: &mut OpenOptions) -> &mut OpenOptions {
    options.custom_flags(OFlags::NONBLOCK.bits().cast_signed())
}

/// No-op: Windows named pipes aren't reachable through a `Dir`, so no open here
/// can block on a peer.
#[cfg(not(unix))]
fn non_blocking(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

/// Creates a new regular file without following or replacing an existing final entry.
/// The descriptor is closed before returning; permissions apply at creation, never through chmod.
pub(super) fn host_create_exclusive(dir: &Dir, rel: &str, permissions: u32, vpath: &str) -> Result<(), MountError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(permissions);
    #[cfg(not(unix))]
    let _ = permissions;
    let file = dir.open_with(rel, &options).map_err(|err| {
        // Windows can report access denied when the name is an existing directory.
        #[cfg(windows)]
        if err.kind() == ErrorKind::PermissionDenied
            && err.raw_os_error().is_some()
            && dir.symlink_metadata(rel).is_ok_and(|meta| meta.is_dir())
        {
            return MountError::io_err(ErrorKind::AlreadyExists, "File exists", vpath);
        }

        map_io(err, vpath)
    })?;
    drop(file);
    Ok(())
}

/// Creates a directory, matching CPython `pathlib.Path.mkdir()` semantics:
///
/// - `exist_ok=False`: always raises `FileExistsError` if the path already exists
///   (whether file or directory), even with `parents=True`.
/// - `exist_ok=True`: silently succeeds only if the path is an existing **directory**.
///   If the path is an existing **file**, raises `FileExistsError` regardless.
pub(super) fn host_mkdir(
    dir: &Dir,
    rel: &str,
    parents: bool,
    exist_ok: bool,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    let result = if parents {
        // `create_dir_all` silently returns `Ok(())` when the directory already exists,
        // so we must check for pre-existing paths ourselves. The lookup follows,
        // matching both CPython and the `parents=false` recovery arm below: a
        // symlink to a directory satisfies `exist_ok` either way.
        match dir.metadata(rel) {
            Ok(meta) if meta.is_dir() => {
                return if exist_ok {
                    Ok(MontyObject::none())
                } else {
                    Err(MountError::io_err(ErrorKind::AlreadyExists, "File exists", vpath))
                };
            }
            Ok(_) => {
                // Path exists but is a file — always an error.
                return Err(MountError::io_err(ErrorKind::AlreadyExists, "File exists", vpath));
            }
            Err(_) => {} // Path doesn't exist, proceed with creation.
        }
        dir.create_dir_all(rel)
    } else {
        dir.create_dir(rel)
    };

    match result {
        Ok(()) => Ok(MontyObject::none()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists && exist_ok && host_is_dir(dir, rel) => {
            Ok(MontyObject::none())
        }
        Err(err) => Err(map_io(err, vpath)),
    }
}

/// Removes a file, or the symlink itself when `rel` names one.
pub(super) fn host_unlink(dir: &Dir, rel: &str, vpath: &str) -> Result<MontyObject, MountError> {
    dir.remove_file(rel).map_err(|err| map_io(err, vpath))?;
    Ok(MontyObject::none())
}

/// Removes an empty directory.
pub(super) fn host_rmdir(dir: &Dir, rel: &str, vpath: &str) -> Result<MontyObject, MountError> {
    dir.remove_dir(rel).map_err(|err| map_io(err, vpath))?;
    Ok(MontyObject::none())
}

/// Returns a `stat_result`-shaped object for a file or directory.
pub(super) fn host_stat(dir: &Dir, rel: &str, vpath: &str) -> Result<MontyObject, MountError> {
    let metadata = dir.metadata(rel).map_err(|err| map_io(err, vpath))?;
    let mtime = mtime_secs(&metadata);
    let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);

    if metadata.is_dir() {
        Ok(dir_stat(0o755, mtime))
    } else {
        Ok(file_stat(0o644, size, mtime))
    }
}

/// Lists visible directory entries within the mount memory budget.
pub(super) fn host_iterdir(
    dir: &Dir,
    rel: &str,
    vpath: &str,
    budget: MemoryBudget,
    deadline: Deadline,
) -> Result<MontyObject, MountError> {
    let entries = host_list_visible_dir_entries(dir, rel, vpath, budget.halved(), deadline)?;
    let mut memory_usage = entries.iter().fold(0_u64, |usage, (name, _)| {
        usage
            .saturating_add(as_u64(name.len()))
            .saturating_add(LISTING_ENTRY_MEMORY_USAGE)
    });
    let mut result = Vec::new();
    for (name, _) in entries {
        let path = format_child_path(vpath, &name);
        memory_usage = memory_usage
            .saturating_add(as_u64(path.len()))
            .saturating_add(LISTING_ENTRY_MEMORY_USAGE);
        budget.check(memory_usage)?;
        result.push(MontyObject::path(path));
    }
    Ok(MontyObject::list(result))
}

/// Bytes charged against a mount's `write_bytes_limit` for each directory
/// `mkdir` creates (one filesystem block), so a write budget also bounds how
/// many directories sandboxed code can leave on the host.
pub const DIRECTORY_WRITE_BYTES: usize = 4096;

/// Validates that writing `bytes` would not exceed the mount's quota.
pub(super) fn check_write_limit(bytes: usize, ctx: &MountContext<'_>) -> Result<(), MountError> {
    if let Some(limit) = ctx.write_bytes_limit {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        if (*ctx.write_bytes_used).saturating_add(bytes) > limit {
            return Err(MountError::WriteLimitExceeded(limit));
        }
    }
    Ok(())
}

/// Charges bytes against the mount's cumulative quota counter.
pub(super) fn commit_write_bytes(bytes: usize, ctx: &mut MountContext<'_>) {
    if ctx.write_bytes_limit.is_some() {
        *ctx.write_bytes_used = (*ctx.write_bytes_used).saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }
}

/// Returns visible real directory entries for `iterdir()` and scans, each
/// described as [`PathInfo::from_host`] would describe it.
///
/// Symlinks are only exposed when they still resolve inside the mount, so
/// iteration does not leak the existence of outbound or broken links, and
/// names that are not UTF-8 are left out. Types come from the listing itself,
/// so only symlinks cost a lookup.
pub(super) fn host_list_visible_dir_entries(
    dir: &Dir,
    rel: &str,
    vpath: &str,
    budget: MemoryBudget,
    deadline: Deadline,
) -> Result<Vec<(String, EntryInfo)>, MountError> {
    // `read_dir` on a missing path reports ENOTDIR, but CPython raises
    // `FileNotFoundError`, so a failure reports the lookup's error if it fails too.
    let read_dir = dir
        .read_dir(rel)
        .map_err(|err| map_io(dir.metadata(rel).err().unwrap_or(err), vpath))?;
    visible_entries(read_dir, dir, rel, vpath, budget, deadline)
}

/// The visible entries of `read_dir`, a listing of mount-relative `rel`, as
/// [`host_list_visible_dir_entries`] returns them; symlinks are resolved from
/// `mount_dir`, the mount's own descriptor, whatever handle produced the listing.
///
/// Polls `deadline` as it reads, since one directory can hold as many entries
/// as the host allows.
pub(super) fn visible_entries(
    read_dir: ReadDir,
    mount_dir: &Dir,
    rel: &str,
    vpath: &str,
    budget: MemoryBudget,
    deadline: Deadline,
) -> Result<Vec<(String, EntryInfo)>, MountError> {
    let mut entries = Vec::new();
    let mut memory_usage = 0_u64;

    for (step, entry) in read_dir.enumerate() {
        deadline.check_every(step)?;
        let entry = entry.map_err(|err| map_io(err, vpath))?;
        let file_type = entry.file_type().map_err(|err| map_io(err, vpath))?;
        let raw_name = entry.file_name();
        // Sandbox paths are strictly UTF-8, so a name that is not cannot be
        // spelled there: its lossy spelling would open a different file or
        // nothing. Such entries are left out (CPython lists them via `surrogateescape`).
        let Some(name) = raw_name.to_str() else {
            continue;
        };

        let info = if file_type.is_symlink() {
            // The lookup must stay path-based so it runs through the descriptor's
            // confinement check — `entry.metadata()` resolves the link without one.
            let Ok(target) = mount_dir.metadata(join_mount_relative(rel, name)) else {
                continue;
            };
            EntryInfo {
                is_dir: target.is_dir(),
                is_file: target.is_file(),
                is_symlink: true,
            }
        } else {
            EntryInfo {
                is_dir: file_type.is_dir(),
                is_file: file_type.is_file(),
                is_symlink: false,
            }
        };
        memory_usage = memory_usage
            .saturating_add(as_u64(name.len()))
            .saturating_add(LISTING_ENTRY_MEMORY_USAGE);
        budget.check(memory_usage)?;
        entries.push((name.to_owned(), info));
    }

    Ok(entries)
}

/// Converts raw bytes to UTF-8 or returns the exact decode failure details
/// (byte range, first bad byte, and CPython's reason wording) so the
/// resulting `UnicodeDecodeError` matches `bytes.decode('utf-8')`.
pub(super) fn bytes_to_utf8(bytes: Vec<u8>) -> Result<String, MountError> {
    String::from_utf8(bytes).map_err(|err| {
        let utf8_error = err.utf8_error();
        let start = utf8_error.valid_up_to();
        let end = utf8_error.error_len().map_or(err.as_bytes().len(), |len| start + len);
        let reason = utf8_error_reason(err.as_bytes()[start], utf8_error.error_len());
        MountError::InvalidUtf8 {
            start,
            end,
            first_byte: err.as_bytes()[start],
            reason,
            data: UnicodeErrorData::decode("utf-8", err.as_bytes(), start, end, reason),
        }
    })
}

/// Returns the current Unix timestamp as seconds since the epoch.
pub(super) fn current_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

/// Seconds since the Unix epoch for a file's mtime, or `0.0` if unavailable.
pub(super) fn mtime_secs(metadata: &Metadata) -> f64 {
    metadata
        .modified()
        .map_or(SystemTime::UNIX_EPOCH, CapSystemTime::into_std)
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

/// Reads a directory modification time, falling back to `now` if needed.
pub(super) fn host_dir_mtime(dir: &Dir, rel: &str) -> f64 {
    dir.metadata(rel)
        .and_then(|metadata| metadata.modified())
        .map_or_else(|_| SystemTime::now(), CapSystemTime::into_std)
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

/// Joins a mount-relative directory path with a child name, yielding the
/// child's own mount-relative path — the coordinate system `Dir` operations
/// and overlay keys share. `""` and `"."` both mean the mount root.
pub(super) fn join_mount_relative(rel: &str, child: &str) -> String {
    if rel.is_empty() || rel == "." {
        child.to_owned()
    } else {
        format!("{rel}/{child}")
    }
}

/// What the four path predicates (`exists`, `is_dir`, `is_file`, `is_symlink`)
/// say about one path, answered together for directory scans.
///
/// `exists`, `is_dir` and `is_file` follow a final symlink; `is_symlink` does
/// not, so a dangling or escaping link is `is_symlink` alone with `exists` false.
/// Not an `Option<EntryInfo>`: listings report that link, and a socket or FIFO
/// exists with all three flags false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PathInfo {
    /// The entry as a scan reports it.
    pub(super) info: EntryInfo,
    /// Whether the path resolves to something inside the mount.
    pub(super) exists: bool,
}

impl PathInfo {
    /// A path that is not there, or not visible.
    pub(super) const ABSENT: Self = Self {
        info: EntryInfo {
            is_dir: false,
            is_file: false,
            is_symlink: false,
        },
        exists: false,
    };

    /// Describes `rel` with one `metadata` and one `symlink_metadata` call,
    /// where the separate predicates would cost four.
    pub(super) fn from_host(dir: &Dir, rel: &str) -> Self {
        let followed = dir.metadata(rel).ok();
        Self {
            info: EntryInfo {
                is_dir: followed.as_ref().is_some_and(Metadata::is_dir),
                is_file: followed.as_ref().is_some_and(Metadata::is_file),
                is_symlink: dir.symlink_metadata(rel).is_ok_and(|meta| meta.is_symlink()),
            },
            exists: followed.is_some(),
        }
    }
}

/// Whether `rel` resolves to a directory inside the mount.
pub(super) fn host_is_dir(dir: &Dir, rel: &str) -> bool {
    dir.metadata(rel).is_ok_and(|meta| meta.is_dir())
}

/// Whether `rel` resolves to a regular file inside the mount.
pub(super) fn host_is_file(dir: &Dir, rel: &str) -> bool {
    dir.metadata(rel).is_ok_and(|meta| meta.is_file())
}

/// Converts a `cap-std` error into a [`MountError`].
///
/// `cap-std` reports both an escape attempt and a genuine in-mount `EACCES` as
/// `PermissionDenied`; the errno tells them apart, since its escape error is
/// synthetic on every platform (Linux maps `EXDEV` through the same
/// constructor). Keeps [`MountError::PathEscape`] meaningful for diagnostics.
pub(super) fn map_io(err: IoError, vpath: &str) -> MountError {
    if err.kind() == ErrorKind::PermissionDenied && err.raw_os_error().is_none() {
        MountError::PathEscape {
            virtual_path: vpath.to_owned(),
        }
    } else {
        MountError::Io(err, vpath.to_owned())
    }
}

/// Rejects an existing `path` that is not a regular file: directories get an
/// `IsADirectory` error, and special files (FIFOs, sockets, devices) get
/// `PermissionDenied`. A missing path passes — write/append create it.
///
/// A path check, so raceable — [`open_regular`] is the guard that decides. This
/// only buys error quality: `IsADirectory` on every platform, where the
/// post-open error depends on what the host's `open` made of the directory.
pub(super) fn reject_non_regular(dir: &Dir, rel: &str, vpath: &str) -> Result<(), MountError> {
    match dir.metadata(rel) {
        Ok(meta) if meta.is_dir() => Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath)),
        Ok(meta) if !meta.is_file() => Err(MountError::io_err(
            ErrorKind::PermissionDenied,
            "Permission denied",
            vpath,
        )),
        _ => Ok(()),
    }
}

/// Formats a child virtual path without introducing duplicate separators.
pub(super) fn format_child_path(parent: &str, child: &str) -> String {
    if parent.ends_with('/') {
        format!("{parent}{child}")
    } else {
        format!("{parent}/{child}")
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor, Write};

    use cap_std::{ambient_authority, fs::Dir};
    use tempfile::TempDir;

    use super::{Deadline, MountContext, MountError, check_write_limit, write_with_charge};

    struct PartialWriter {
        data: Cursor<Vec<u8>>,
        remaining: usize,
    }

    impl Write for PartialWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other("injected write failure"));
            }
            let count = bytes.len().min(self.remaining);
            self.remaining -= count;
            self.data.write(&bytes[..count])
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn partial_positional_write_retains_its_quota_reservation() {
        let temp = TempDir::new().unwrap();
        let dir = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
        let mut used = 0;
        let mut ctx = MountContext {
            mount_virtual: "/mnt",
            mount_dir: &dir,
            write_bytes_used: &mut used,
            write_bytes_limit: Some(3),
            memory_usage_limit: 1024,
            deadline: Deadline::after(None),
        };
        let mut file = PartialWriter {
            data: Cursor::new(Vec::new()),
            remaining: 1,
        };
        check_write_limit(3, &ctx).unwrap();
        assert!(write_with_charge(&mut file, b"abc", 3, &mut ctx, "/mnt/file").is_err());
        assert_eq!(file.data.into_inner(), b"a");
        assert_eq!(*ctx.write_bytes_used, 3);
        assert!(matches!(
            check_write_limit(1, &ctx),
            Err(MountError::WriteLimitExceeded(3))
        ));
    }
}
