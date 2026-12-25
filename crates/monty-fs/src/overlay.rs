//! Overlay-backed filesystem behavior for in-memory copy-on-write mounts.
//!
//! Reads consult overlay entries first and fall through to the real host
//! filesystem when no overlay entry is present. Writes and deletions stay in
//! memory so the real mounted directory is never modified.

use std::io::{self, ErrorKind};

use ahash::AHashSet;
use cap_std::fs::{Dir, Metadata, ReadDir};
use monty_types::{FileMode, MontyObject, dir_stat, file_stat, normalize_virtual_path, scan::EntryInfo};

use super::{
    common::{
        DIRECTORY_WRITE_BYTES, LISTING_ENTRY_MEMORY_USAGE, MemoryBudget, MountContext, PathInfo, as_u64, bytes_to_utf8,
        check_write_limit, commit_write_bytes, current_timestamp, format_child_path, host_dir_mtime, host_is_dir,
        host_is_file, host_list_visible_dir_entries, host_read_bytes, host_read_text, host_stat, join_mount_relative,
        map_io, read_file_limited, reject_non_regular, reject_write_past_eof, visible_entries,
    },
    dispatch::{FsRequest, file_handle_result},
    error::MountError,
    overlay_state::{ENTRY_MEMORY_USAGE, OverlayEntry, OverlayFile, OverlayFileRef, OverlayState},
    path_security::{
        MountRelativePath, reject_drive_or_unc_segments, reject_null_bytes, resolve_virtual_path, strip_mount_prefix,
    },
};

/// Conservative per-entry charge while capturing a real directory tree for a
/// rename: result-vec slot, recursion-queue slot, and `OverlayEntry` metadata.
/// Key strings and host paths are charged separately by length.
const REAL_DESCENDANT_MEMORY_USAGE: u64 = 512;

/// Resolves a virtual path to the mount-relative overlay key.
///
/// Keys never reach a host path, but are rejected on the same grounds one
/// would be — a name only this mode accepts is a divergence in itself. That
/// includes null bytes, which no syscall is ever reached to refuse here.
fn relative_path(path: &str, ctx: &MountContext<'_>) -> Result<String, MountError> {
    reject_null_bytes(path)?;
    let normalized = normalize_virtual_path(path);
    let relative = strip_mount_prefix(&normalized, ctx.mount_virtual)
        .map(str::to_owned)
        .ok_or_else(|| MountError::NoMountPoint(path.to_owned()))?;
    reject_drive_or_unc_segments(&relative, &normalized)?;
    Ok(relative)
}

/// Resolves a virtual path for host fallthrough, refusing symlinked paths.
///
/// Every overlay operation that names a host path goes through here, so the
/// mode's rule — it never follows a symlink — is enforced in one place rather
/// than re-derived per operation.
///
/// **This is a coherence policy, not the sandbox boundary, and it is not
/// atomic with the operation that follows.** A host actor can swap a symlink
/// into the path after the walk and before the read; the read then follows it.
/// What bounds that is the descriptor: `Mount::dir` cannot resolve past the
/// mount root and refuses an absolute target, so the worst case is in-mount
/// content served under an aliased name — the same window the host already has
/// by replacing a file outright (see `limitations/filesystem.md`). Nor is the
/// walk itself atomic: each descent follows, so a component that is a directory
/// when classified and a symlink when opened is descended through.
///
/// Both windows are the same size and end the same way, so narrowing one alone
/// buys nothing: the walk hands back a *path*, which the operation re-resolves
/// from the mount root whatever the walk held. Closing this would mean opening
/// every component no-follow **and** running the operation against the
/// descriptor the walk ends on.
///
/// The `Symlink` arms downstream are therefore not redundant: where a caller
/// does re-classify, a link swapped in mid-operation lands on a refusal rather
/// than in a `File` arm.
fn resolve_real(vpath: &str, ctx: &MountContext<'_>) -> Result<MountRelativePath, MountError> {
    let target = resolve_virtual_path(vpath, ctx.mount_virtual)?;
    reject_symlink_chain(ctx.mount_dir, target.for_dir_op(), vpath)?;
    Ok(target)
}

/// Refuses `rel` if any component of it is a symlink.
///
/// Overlay entries are keyed by name, but a symlink resolves on the *host* and
/// so bypasses every entry keyed under its target's name: a read through one
/// serves content the overlay has already replaced or deleted. No in-memory
/// representation fixes that — the link is a second name for a file the
/// overlay only knows by the first — so the mode refuses symlinks outright.
///
/// The whole chain is walked because a single lookup of the final component
/// resolves *through* intermediate links without ever seeing them.
fn reject_symlink_chain(dir: &Dir, rel: &str, vpath: &str) -> Result<(), MountError> {
    if rel.is_empty() || rel == "." {
        return Ok(());
    }
    let mut walk = ComponentWalk::new(dir);
    for component in rel.split('/') {
        match walk.step(component, vpath)? {
            RealTarget::Symlink => {
                return Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                });
            }
            // Nothing is reachable below a missing component or a plain file,
            // so no deeper link can be followed either. The operation this
            // guards still raises what a whole-path lookup would have.
            RealTarget::Absent | RealTarget::File => return Ok(()),
            RealTarget::Dir => {}
        }
    }
    Ok(())
}

/// Re-checks a stored ref's path before dereferencing it.
///
/// The path was link-free when it was captured, but a lazy ref is precisely a
/// path held across time, and the host can replace any component of it in the
/// meantime. The descriptor still confines the read, so this is not what stops
/// an escape — it is what keeps the mode's "never follow a symlink" rule true
/// for refs, which would otherwise serve a different file under the old name.
fn checked_ref_path<'r>(
    file_ref: &'r OverlayFileRef,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<&'r str, MountError> {
    reject_symlink_chain(ctx.mount_dir, &file_ref.relative, vpath)?;
    Ok(&file_ref.relative)
}

/// Returns budget available for a transient result alongside retained state.
pub(super) fn available_memory(state: &OverlayState, ctx: &MountContext<'_>) -> Result<MemoryBudget, MountError> {
    let available = ctx
        .memory_usage_limit
        .checked_sub(state.memory_usage())
        .ok_or(MountError::MemoryUsageLimitExceeded(ctx.memory_usage_limit))?;
    Ok(MemoryBudget {
        available,
        limit: ctx.memory_usage_limit,
    })
}

/// Executes a parsed filesystem request using overlay semantics.
///
/// Truncating writes move their payload into overlay storage; appends borrow
/// it (extending the retained buffer copies regardless).
pub(super) fn execute(
    request: FsRequest,
    ctx: &mut MountContext<'_>,
    state: &mut OverlayState,
) -> Result<MontyObject, MountError> {
    match request {
        FsRequest::Exists { path } => exists(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::IsFile { path } => is_file(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::IsDir { path } => is_dir(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::IsSymlink { path } => Ok(is_symlink(state, &relative_path(&path, ctx)?, ctx, &path)),
        FsRequest::ReadText { path } => read_text(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::ReadBytes { path } => read_bytes(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::WriteText { path, data } => write_text(state, &path, data, ctx),
        FsRequest::WriteBytes { path, data } => write_bytes(state, &path, data, ctx),
        FsRequest::AppendText { path, data } => append_text(state, &path, &data, ctx),
        FsRequest::AppendBytes { path, data } => append_bytes(state, &path, &data, ctx),
        FsRequest::WriteBytesAt { path, offset, data } => write_bytes_at(state, &path, offset, &data, ctx),
        FsRequest::Mkdir {
            path,
            parents,
            exist_ok,
        } => mkdir(state, &relative_path(&path, ctx)?, parents, exist_ok, ctx, &path),
        FsRequest::Unlink { path } => unlink(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::Rmdir { path } => rmdir(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::Iterdir { path } => iterdir(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::Stat { path } => stat(state, &relative_path(&path, ctx)?, ctx, &path),
        FsRequest::Rename { src, dst } => rename(state, &src, &dst, ctx).map_err(|err| err.for_rename(&src, &dst)),
        FsRequest::Resolve { path } | FsRequest::Absolute { path } => {
            Ok(MontyObject::path(normalize_virtual_path(&path).into_owned()))
        }
        FsRequest::CreateExclusive { path, mode, .. } => create_exclusive(state, &path, mode, ctx),
        FsRequest::Open { path, mode } => open(state, &path, mode, ctx),
    }
}

/// Reserves an unoccupied visible name entirely in the overlay, including over a tombstone.
fn create_exclusive(
    state: &mut OverlayState,
    path: &str,
    mode: FileMode,
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    let relative = relative_path(path, ctx)?;
    ensure_parent_exists(state, &relative, ctx, path)?;
    // The mutable borrow prevents another overlay operation between checking and inserting.
    // Concurrent changes to the host backing directory are unsupported.
    let occupied = match state.get(&relative) {
        Some(OverlayEntry::Deleted) => false,
        Some(_) => true,
        None => {
            let target = resolve_virtual_path(path, ctx.mount_virtual)?;
            !matches!(
                classify_target(ctx.mount_dir, target.for_dir_op(), path)?,
                RealTarget::Absent
            )
        }
    };
    if occupied {
        return Err(MountError::io_err(ErrorKind::AlreadyExists, "File exists", path));
    }
    check_write_limit(0, ctx)?;
    state.insert(
        relative,
        OverlayEntry::File(OverlayFile {
            content: Vec::new(),
            mtime: current_timestamp(),
        }),
        ctx.memory_usage_limit,
    )?;
    Ok(file_handle_result(path, mode))
}

/// Performs the open-time effect for `open()` against overlay state.
///
/// `Read` checks the file exists (in the overlay or via real-filesystem
/// fallthrough); `Write` truncates by inserting an empty overlay file;
/// `Append` creates the file if missing while preserving existing content.
/// All writes stay in the overlay — the real mounted directory is untouched.
fn open(
    state: &mut OverlayState,
    path: &str,
    file_mode: FileMode,
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    match file_mode {
        FileMode::Read(_) | FileMode::ReadUpdate(_) => {
            let relative = relative_path(path, ctx)?;
            match state.get(&relative) {
                Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => {}
                Some(OverlayEntry::Directory { .. }) => {
                    return Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", path));
                }
                Some(OverlayEntry::Deleted) => return Err(MountError::not_found(path)),
                None => match resolve_real_path_state(path, ctx, OnLookupFailure::Propagate)? {
                    RealPathState::Present(rel) if host_is_dir(ctx.mount_dir, &rel) => {
                        return Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", path));
                    }
                    RealPathState::Present(_) => {}
                    RealPathState::Missing => return Err(MountError::not_found(path)),
                },
            }
        }
        // `write_text` with empty data gives exactly the truncating
        // create-or-clobber semantics `open(w)` needs.
        FileMode::Write(_) | FileMode::WriteUpdate(_) => {
            write_text(state, path, String::new(), ctx)?;
        }
        // `open(a)` only needs the file to exist — it must NOT pull the real
        // file's content into the overlay, because that would O(file_size)
        // copy on every `open(..., 'a')` even when the handle is closed
        // without writing. Just create-if-missing; the append-time bytes
        // pull only happens if user code actually writes.
        FileMode::Append(_) | FileMode::AppendUpdate(_) => {
            ensure_append_target_exists(state, path, ctx)?;
        }
    }
    Ok(file_handle_result(path, file_mode))
}

/// Ensures the append target exists without pulling real-file content into
/// the overlay.
///
/// Used by `open(path, 'a')` so that opening an append handle on a 1GB real
/// file does not copy 1GB of bytes into the overlay just to satisfy "create
/// if missing" semantics. If the file already exists (either in overlay or
/// on the real backing store) this is a no-op; if it does not, an empty
/// overlay file is inserted.
fn ensure_append_target_exists(
    state: &mut OverlayState,
    vpath: &str,
    ctx: &mut MountContext<'_>,
) -> Result<(), MountError> {
    let relative = relative_path(vpath, ctx)?;
    match state.get(&relative) {
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => Ok(()),
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        Some(OverlayEntry::Deleted) => {
            ensure_parent_exists(state, &relative, ctx, vpath)?;
            state.insert(
                relative,
                OverlayEntry::File(OverlayFile {
                    content: Vec::new(),
                    mtime: current_timestamp(),
                }),
                ctx.memory_usage_limit,
            )?;
            Ok(())
        }
        None => {
            // `resolve_real` refuses a symlink anywhere in the path here rather
            // than at the first append, so `open` fails where the user asked.
            let target = resolve_real(vpath, ctx)?;
            match classify_target(ctx.mount_dir, target.for_dir_op(), vpath)? {
                RealTarget::Dir => Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath)),
                RealTarget::Symlink => Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                }),
                RealTarget::File => ensure_parent_exists(state, &relative, ctx, vpath),
                RealTarget::Absent => {
                    ensure_parent_exists(state, &relative, ctx, vpath)?;
                    state.insert(
                        relative,
                        OverlayEntry::File(OverlayFile {
                            content: Vec::new(),
                            mtime: current_timestamp(),
                        }),
                        ctx.memory_usage_limit,
                    )?;
                    Ok(())
                }
            }
        }
    }
}

/// Implements `Path.exists()` against overlay state plus real filesystem fallback.
fn exists(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    let exists = match state.get(relative) {
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_) | OverlayEntry::Directory { .. }) => true,
        Some(OverlayEntry::Deleted) => false,
        None => match resolve_real_path_state(vpath, ctx, OnLookupFailure::Missing)? {
            RealPathState::Present(_) => true,
            RealPathState::Missing => false,
        },
    };
    Ok(MontyObject::bool(exists))
}

/// Implements `Path.is_file()` against overlay state plus real filesystem fallback.
fn is_file(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    let is_file = match state.get(relative) {
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => true,
        Some(OverlayEntry::Directory { .. } | OverlayEntry::Deleted) => false,
        None => match resolve_real_path_state(vpath, ctx, OnLookupFailure::Missing)? {
            RealPathState::Present(rel) => host_is_file(ctx.mount_dir, &rel),
            RealPathState::Missing => false,
        },
    };
    Ok(MontyObject::bool(is_file))
}

/// Implements `Path.is_dir()` against overlay state plus real filesystem fallback.
fn is_dir(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    let is_dir = match state.get(relative) {
        Some(OverlayEntry::Directory { .. }) => true,
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_) | OverlayEntry::Deleted) => false,
        None => match resolve_real_path_state(vpath, ctx, OnLookupFailure::Missing)? {
            RealPathState::Present(rel) => host_is_dir(ctx.mount_dir, &rel),
            RealPathState::Missing => false,
        },
    };
    Ok(MontyObject::bool(is_dir))
}

/// Implements `Path.is_symlink()`. Overlay entries are never symlinks.
///
/// Infallible: a refused or unreadable path is simply not a symlink, since a
/// predicate must not raise.
fn is_symlink(state: &OverlayState, relative: &str, ctx: &MountContext<'_>, vpath: &str) -> MontyObject {
    let is_symlink = match state.get(relative) {
        Some(_) => false,
        None => real_is_symlink(ctx, vpath),
    };
    MontyObject::bool(is_symlink)
}

/// Whether the real entry at `vpath` is a symlink. The one question a symlink
/// may answer, since it reports only that the name is a link and nothing about
/// the target — CPython answers the same. The parent chain must still be
/// link-free, or the name is not the one the sandbox thinks it is.
fn real_is_symlink(ctx: &MountContext<'_>, vpath: &str) -> bool {
    resolve_virtual_path(vpath, ctx.mount_virtual).is_ok_and(|target| {
        let rel = target.for_dir_op();
        let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        reject_symlink_chain(ctx.mount_dir, parent, vpath).is_ok()
            && ctx.mount_dir.symlink_metadata(rel).is_ok_and(|meta| meta.is_symlink())
    })
}

/// Answers the four path predicates for a directory scan in one lookup, as
/// [`exists`], [`is_dir`], [`is_file`] and [`is_symlink`] would answer each:
/// overlay entries are never symlinks, and a real path the mode refuses
/// (through a symlink, say) is absent but may still be a symlink itself.
///
/// `lstat_real` may `lstat` a real path the overlay does not hold, given its
/// mount-relative form, through a chain of directories it found link-free;
/// `None` walks and checks the chain here instead.
pub(super) fn path_info(
    path: &str,
    ctx: &MountContext<'_>,
    state: &OverlayState,
    lstat_real: impl FnOnce(&str) -> Option<io::Result<Metadata>>,
) -> Result<PathInfo, MountError> {
    let relative = relative_path(path, ctx)?;
    let described = |is_dir: bool, is_file: bool| PathInfo {
        info: EntryInfo {
            is_dir,
            is_file,
            is_symlink: false,
        },
        exists: true,
    };
    Ok(match state.get(&relative) {
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => described(false, true),
        Some(OverlayEntry::Directory { .. }) => described(true, false),
        Some(OverlayEntry::Deleted) => PathInfo::ABSENT,
        None => match resolve_virtual_path(path, ctx.mount_virtual)
            .ok()
            .and_then(|target| lstat_real(target.for_dir_op()))
        {
            // As `real_path_info` classifies the name once its parents are known link-free.
            Some(Ok(meta)) if meta.is_symlink() => PathInfo {
                info: SYMLINK_ONLY,
                exists: false,
            },
            Some(Ok(meta)) => described(meta.is_dir(), meta.is_file()),
            Some(Err(_)) => PathInfo::ABSENT,
            None => real_path_info(path, ctx),
        },
    })
}

/// Lists the directory `path` for a scan, describing each entry as [`path_info`]
/// on it would, from the listing alone: overlay entries by kind, real ones by
/// the type their directory entry records.
///
/// `budget` is what is left of the scan's. `open_real` may list a real
/// directory the overlay does not hold, given its mount-relative path, through
/// a chain of directories it found link-free; `None` resolves and checks the
/// path here instead, raising what that finds.
pub(super) fn scan_list(
    path: &str,
    ctx: &MountContext<'_>,
    state: &OverlayState,
    budget: MemoryBudget,
    open_real: impl FnOnce(&str) -> Option<ReadDir>,
) -> Result<Vec<(String, EntryInfo)>, MountError> {
    let relative = relative_path(path, ctx)?;
    let opened = if state.get(&relative).is_none() {
        resolve_virtual_path(path, ctx.mount_virtual).ok().and_then(|target| {
            let rel = target.for_dir_op();
            open_real(rel).map(|read_dir| (rel.to_owned(), Some(read_dir)))
        })
    } else {
        None
    };
    let host_dir_to_merge = match opened {
        Some(opened) => Some(opened),
        None => real_dir_to_merge(state, &relative, ctx, path)?.map(|rel| (rel, None)),
    };
    let mut seen_names: AHashSet<&str> = AHashSet::new();
    let mut entries = Vec::new();
    let mut transient_usage = 0_u64;

    let prefix = directory_prefix(&relative);
    for (name, entry) in overlay_children(state, &prefix) {
        // Charged for the dedup set and the listed copy.
        transient_usage = transient_usage
            .saturating_add(as_u64(name.len().saturating_mul(2)))
            .saturating_add(LISTING_ENTRY_MEMORY_USAGE);
        budget.check(transient_usage)?;
        seen_names.insert(name);
        let (is_dir, is_file) = match entry {
            OverlayEntry::Deleted => continue,
            OverlayEntry::Directory { .. } => (true, false),
            OverlayEntry::File(_) | OverlayEntry::RealFileRef(_) => (false, true),
        };
        let info = EntryInfo {
            is_dir,
            is_file,
            is_symlink: false,
        };
        entries.push((name.to_owned(), info));
    }

    if let Some((host_dir, read_dir)) = host_dir_to_merge {
        let remaining = budget.shrink(transient_usage)?;
        let listing = match read_dir {
            Some(read_dir) => visible_entries(read_dir, ctx.mount_dir, &host_dir, path, remaining)?,
            None => host_list_visible_dir_entries(ctx.mount_dir, &host_dir, path, remaining)?,
        };
        for (name, info) in listing {
            if !seen_names.contains(name.as_str()) {
                // The mode never follows a link, so one is a symlink and nothing more.
                let info = if info.is_symlink { SYMLINK_ONLY } else { info };
                entries.push((name, info));
            }
        }
    }
    Ok(entries)
}

/// How the mode describes a real symlink: never followed, so neither a file nor a directory.
const SYMLINK_ONLY: EntryInfo = EntryInfo {
    is_dir: false,
    is_file: false,
    is_symlink: true,
};

/// [`path_info`] for a path the overlay does not answer, in one walk of the
/// parent chain and one `lstat` of the name, where asking each predicate would
/// walk and stat the path again per predicate. As [`real_is_symlink`] says,
/// the chain must be link-free for the name to be the sandbox's; a link at the
/// end is reported as one and nothing more, since the mode never follows it.
fn real_path_info(vpath: &str, ctx: &MountContext<'_>) -> PathInfo {
    let Ok(target) = resolve_virtual_path(vpath, ctx.mount_virtual) else {
        return PathInfo::ABSENT;
    };
    let rel = target.for_dir_op();
    let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
    if reject_symlink_chain(ctx.mount_dir, parent, vpath).is_err() {
        return PathInfo::ABSENT;
    }
    let described = |is_dir: bool, is_file: bool, exists: bool| PathInfo {
        info: EntryInfo {
            is_dir,
            is_file,
            is_symlink: false,
        },
        exists,
    };
    match classify_target(ctx.mount_dir, rel, vpath) {
        Ok(RealTarget::Symlink) => PathInfo {
            info: SYMLINK_ONLY,
            exists: false,
        },
        Ok(RealTarget::Dir) => described(true, false, true),
        // Not a symlink, so following changes nothing: one `stat` tells a regular file from a device or pipe.
        Ok(RealTarget::File) => described(false, host_is_file(ctx.mount_dir, rel), true),
        Ok(RealTarget::Absent) | Err(_) => PathInfo::ABSENT,
    }
}

/// Reads text from the overlay or from the real filesystem on fallback.
fn read_text(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::File(file)) => {
            available_memory(state, ctx)?.check(as_u64(file.content.len()))?;
            Ok(MontyObject::string(bytes_to_utf8(file.content.clone())?))
        }
        Some(OverlayEntry::RealFileRef(file_ref)) => {
            let rel = checked_ref_path(file_ref, ctx, vpath)?;
            host_read_text(ctx.mount_dir, rel, vpath, available_memory(state, ctx)?)
        }
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        Some(OverlayEntry::Deleted) => Err(MountError::not_found(vpath)),
        None => {
            let target = resolve_real(vpath, ctx)?;
            host_read_text(ctx.mount_dir, target.for_dir_op(), vpath, available_memory(state, ctx)?)
        }
    }
}

/// Reads bytes from the overlay or from the real filesystem on fallback.
fn read_bytes(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::File(file)) => {
            available_memory(state, ctx)?.check(as_u64(file.content.len()))?;
            Ok(MontyObject::bytes(file.content.clone()))
        }
        Some(OverlayEntry::RealFileRef(file_ref)) => {
            let rel = checked_ref_path(file_ref, ctx, vpath)?;
            host_read_bytes(ctx.mount_dir, rel, vpath, available_memory(state, ctx)?)
        }
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        Some(OverlayEntry::Deleted) => Err(MountError::not_found(vpath)),
        None => {
            let target = resolve_real(vpath, ctx)?;
            host_read_bytes(ctx.mount_dir, target.for_dir_op(), vpath, available_memory(state, ctx)?)
        }
    }
}

/// Writes text into the overlay after validating quota and parent existence.
/// Takes the payload by value so the retained content is a move, not a copy.
fn write_text(
    state: &mut OverlayState,
    vpath: &str,
    data: String,
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    // The return value is the CPython char count — computed up front since
    // the bytes move into the overlay below.
    let char_count = data.chars().count();
    let byte_len = data.len();
    check_write_limit(byte_len, ctx)?;
    let relative = relative_path(vpath, ctx)?;
    ensure_parent_exists(state, &relative, ctx, vpath)?;
    reject_directory_target(state, &relative, ctx, vpath)?;
    state.check_file_replacement(&relative, byte_len, ctx.memory_usage_limit)?;

    state.insert(
        relative,
        OverlayEntry::File(OverlayFile {
            content: data.into_bytes(),
            mtime: current_timestamp(),
        }),
        ctx.memory_usage_limit,
    )?;

    commit_write_bytes(byte_len, ctx);
    Ok(MontyObject::int(i64::try_from(char_count).unwrap_or(i64::MAX)))
}

/// Writes bytes into the overlay after validating quota and parent existence.
/// Takes the payload by value so the retained content is a move, not a copy.
fn write_bytes(
    state: &mut OverlayState,
    vpath: &str,
    data: Vec<u8>,
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    let byte_len = data.len();
    check_write_limit(byte_len, ctx)?;
    let relative = relative_path(vpath, ctx)?;
    ensure_parent_exists(state, &relative, ctx, vpath)?;
    reject_directory_target(state, &relative, ctx, vpath)?;
    state.check_file_replacement(&relative, byte_len, ctx.memory_usage_limit)?;

    state.insert(
        relative,
        OverlayEntry::File(OverlayFile {
            content: data,
            mtime: current_timestamp(),
        }),
        ctx.memory_usage_limit,
    )?;

    commit_write_bytes(byte_len, ctx);
    Ok(MontyObject::int(i64::try_from(byte_len).unwrap_or(i64::MAX)))
}

/// Appends text in the overlay without leaving a host file handle open.
fn append_text(
    state: &mut OverlayState,
    vpath: &str,
    data: &str,
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    append_bytes(state, vpath, data.as_bytes(), ctx)?;
    Ok(MontyObject::int(
        i64::try_from(data.chars().count()).unwrap_or(i64::MAX),
    ))
}

/// Appends bytes in the overlay, copying through real mounted content if needed.
///
/// Existing overlay files are extended in place ([`OverlayState::append_file`]) —
/// cloning and re-inserting would make repeated appends to the same file
/// O(n²) in total content. A real backing file is read only after its final
/// size is known to fit the mount memory budget.
fn append_bytes(
    state: &mut OverlayState,
    vpath: &str,
    data: &[u8],
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    let relative = relative_path(vpath, ctx)?;
    ensure_parent_exists(state, &relative, ctx, vpath)?;
    reject_directory_target(state, &relative, ctx, vpath)?;
    let target_is_overlay_file = matches!(state.get(&relative), Some(OverlayEntry::File(_)));
    let existing_len = existing_file_len(state, &relative, ctx, vpath)?;
    let charged_bytes = if ctx.write_bytes_limit.is_some() && !target_is_overlay_file {
        existing_len.saturating_add(data.len())
    } else {
        data.len()
    };
    check_write_limit(charged_bytes, ctx)?;

    if !state.append_file(&relative, data, current_timestamp(), ctx.memory_usage_limit)? {
        let final_len = existing_len.saturating_add(data.len());
        state.check_file_replacement(&relative, final_len, ctx.memory_usage_limit)?;
        let budget = available_memory(state, ctx)?;
        budget.check(as_u64(final_len))?;
        let mut content = existing_file_bytes(state, &relative, ctx, vpath, budget.shrink(as_u64(data.len()))?)?;
        content.extend_from_slice(data);
        state.insert(
            relative,
            OverlayEntry::File(OverlayFile {
                content,
                mtime: current_timestamp(),
            }),
            ctx.memory_usage_limit,
        )?;
    }

    commit_write_bytes(charged_bytes, ctx);
    Ok(MontyObject::int(i64::try_from(data.len()).unwrap_or(i64::MAX)))
}

/// Overwrites the visible file; backing content is copied into the overlay once.
fn write_bytes_at(
    state: &mut OverlayState,
    vpath: &str,
    offset: u64,
    data: &[u8],
    ctx: &mut MountContext<'_>,
) -> Result<MontyObject, MountError> {
    open(state, vpath, FileMode::Read(true), ctx)?;
    let relative = relative_path(vpath, ctx)?;
    reject_directory_target(state, &relative, ctx, vpath)?;
    let existing_len = existing_file_len(state, &relative, ctx, vpath)?;
    let retained = matches!(state.get(&relative), Some(OverlayEntry::File(_)));
    reject_write_past_eof(offset, as_u64(existing_len), data.len())?;
    if data.is_empty() {
        check_write_limit(0, ctx)?;
        return Ok(MontyObject::int(0));
    }
    let end = usize::try_from(offset)
        .ok()
        .and_then(|offset| offset.checked_add(data.len()))
        .ok_or_else(|| MountError::InvalidArgument("write range is too large".to_owned()))?;
    let final_len = existing_len.max(end);
    // The first mutation of a backing file materializes its whole content in memory.
    let charge = if retained { data.len() } else { final_len };
    check_write_limit(charge, ctx)?;
    state.check_file_replacement(&relative, final_len, ctx.memory_usage_limit)?;
    let offset =
        usize::try_from(offset).map_err(|_| MountError::InvalidArgument("write offset is too large".to_owned()))?;
    if !state.write_file_at(&relative, offset, data, current_timestamp(), ctx.memory_usage_limit)? {
        let budget = available_memory(state, ctx)?;
        budget.check(as_u64(final_len))?;
        let mut content = existing_file_bytes(state, &relative, ctx, vpath, budget)?;
        content.resize(content.len().max(end), 0);
        content[offset..end].copy_from_slice(data);
        state.insert(
            relative,
            OverlayEntry::File(OverlayFile {
                content,
                mtime: current_timestamp(),
            }),
            ctx.memory_usage_limit,
        )?;
    }
    commit_write_bytes(charge, ctx);
    Ok(MontyObject::int(i64::try_from(data.len()).unwrap_or(i64::MAX)))
}

/// Returns the visible file length for append accounting without loading bytes.
///
/// Overlay append may need to copy a real backing file into memory before
/// extending it. Counting that existing file size before materialization keeps
/// `write_bytes_limit` aligned with the amount of overlay memory the operation
/// can create.
fn existing_file_len(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<usize, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::File(file)) => Ok(file.content.len()),
        Some(OverlayEntry::Deleted) => Ok(0),
        Some(OverlayEntry::RealFileRef(file_ref)) => {
            file_len(ctx.mount_dir, checked_ref_path(file_ref, ctx, vpath)?, vpath)
        }
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        None => match resolve_real_path_state(vpath, ctx, OnLookupFailure::Propagate)? {
            RealPathState::Present(rel) => file_len(ctx.mount_dir, &rel, vpath),
            RealPathState::Missing => Ok(0),
        },
    }
}

/// Returns a host file's byte length for quota checks.
///
/// File sizes larger than addressable memory saturate so quota comparison fails
/// closed instead of wrapping before the overlay tries to allocate.
fn file_len(dir: &Dir, rel: &str, vpath: &str) -> Result<usize, MountError> {
    reject_non_regular(dir, rel, vpath)?;
    let len = dir.metadata(rel).map_err(|error| map_io(error, vpath))?.len();
    Ok(usize::try_from(len).unwrap_or(usize::MAX))
}

/// Loads the current visible file content for append operations.
fn existing_file_bytes(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
    budget: MemoryBudget,
) -> Result<Vec<u8>, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::File(file)) => {
            budget.check(as_u64(file.content.len()))?;
            Ok(file.content.clone())
        }
        Some(OverlayEntry::Deleted) => Ok(Vec::new()),
        Some(OverlayEntry::RealFileRef(file_ref)) => {
            let rel = checked_ref_path(file_ref, ctx, vpath)?;
            read_file_limited(ctx.mount_dir, rel, vpath, budget)
        }
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        None => match resolve_real_path_state(vpath, ctx, OnLookupFailure::Propagate)? {
            RealPathState::Present(rel) => read_file_limited(ctx.mount_dir, &rel, vpath, budget),
            RealPathState::Missing => Ok(Vec::new()),
        },
    }
}

/// Rejects writes when the target path is an existing directory or a symlink.
///
/// On real filesystems, writing to a directory returns `EISDIR`; the overlay
/// enforces the same. A direct mount writes *through* a symlink to its target,
/// which the overlay cannot replicate without aliasing the name, so writing
/// over any symlink raises `PermissionError` instead of silently shadowing it.
fn reject_directory_target(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<(), MountError> {
    match state.get(relative) {
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        // An overlay file, ref, or tombstone already shadows whatever is real.
        Some(_) => Ok(()),
        None => {
            // Propagated, not swallowed: a path policy rejection here is the
            // same refusal a direct mount raises, and discarding it let names
            // only this mode accepts (embedded nulls) through to a write.
            let target = resolve_real(vpath, ctx)?;
            match classify_target(ctx.mount_dir, target.for_dir_op(), vpath)? {
                RealTarget::Dir => Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath)),
                RealTarget::Symlink => Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                }),
                RealTarget::File | RealTarget::Absent => Ok(()),
            }
        }
    }
}

/// Ensures every component of `relative`'s parent chain is a directory the
/// overlay may write beneath.
///
/// The chain is walked component by component because a single lookup of the
/// immediate parent resolves *through* intermediate symlinks without seeing
/// them — and overlay writes must refuse symlinks anywhere in the path, not
/// just at its end (see `limitations/filesystem.md`).
fn ensure_parent_exists(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<(), MountError> {
    let Some((parents, _)) = relative.rsplit_once('/') else {
        return Ok(());
    };
    let mut walk = ComponentWalk::new(ctx.mount_dir);
    let mut current = String::new();
    for component in parents.split('/') {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(component);
        // Stepped even where the overlay answers, so the descriptor keeps pace
        // with the key: a real directory below an overlay one is still reached
        // by a single-component lookup. An overlay-only parent exhausts the
        // walk at its first component, after which stepping is free.
        let real = walk.step(component, vpath)?;
        match state.get(&current) {
            // Overlay directories are symlink-free by construction.
            Some(OverlayEntry::Directory { .. }) => {}
            Some(_) => return Err(MountError::not_found(vpath)),
            None => match real {
                RealTarget::Dir => {}
                RealTarget::Symlink => {
                    return Err(MountError::PathEscape {
                        virtual_path: vpath.to_owned(),
                    });
                }
                RealTarget::File | RealTarget::Absent => return Err(MountError::not_found(vpath)),
            },
        }
    }
    Ok(())
}

/// Creates a directory inside the overlay. Each directory it records, parents
/// included, costs [`DIRECTORY_WRITE_BYTES`]; both limits are checked before any is recorded.
fn mkdir(
    state: &mut OverlayState,
    relative: &str,
    parents: bool,
    exist_ok: bool,
    ctx: &mut MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::Directory { .. }) => {
            return if exist_ok {
                Ok(MontyObject::none())
            } else {
                Err(MountError::io_err(ErrorKind::AlreadyExists, "File exists", vpath))
            };
        }
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => {
            return Err(MountError::io_err(ErrorKind::AlreadyExists, "File exists", vpath));
        }
        Some(OverlayEntry::Deleted) => {}
        None => {
            // Propagated, not swallowed: discarding this refusal created an
            // overlay directory shadowing the symlink it had just refused.
            let target = resolve_real(vpath, ctx)?;
            match classify_target(ctx.mount_dir, target.for_dir_op(), vpath)? {
                RealTarget::Dir if exist_ok => return Ok(MontyObject::none()),
                // Either a file (always an error) or a dir with exist_ok=false.
                RealTarget::Dir | RealTarget::File => {
                    return Err(MountError::io_err(ErrorKind::AlreadyExists, "File exists", vpath));
                }
                // Re-classification closes the final-component window after
                // `resolve_real`: a link swapped in there is still refused.
                RealTarget::Symlink => {
                    return Err(MountError::PathEscape {
                        virtual_path: vpath.to_owned(),
                    });
                }
                RealTarget::Absent => {}
            }
        }
    }

    let to_create = if parents {
        overlay_dirs_to_create(state, relative, ctx)?
    } else {
        ensure_parent_exists(state, relative, ctx, vpath)?;
        vec![relative.to_owned()]
    };
    // both limits are checked for every directory before any is recorded
    let charge = to_create.len().saturating_mul(DIRECTORY_WRITE_BYTES);
    check_write_limit(charge, ctx)?;
    let mtime = current_timestamp();
    let entry = OverlayEntry::Directory { mtime };
    state.check_replacements(
        to_create.iter().map(|dir| (dir.as_str(), &entry)),
        ctx.memory_usage_limit,
    )?;
    for dir in to_create {
        state.insert_unchecked(dir, OverlayEntry::Directory { mtime });
    }
    commit_write_bytes(charge, ctx);
    Ok(MontyObject::none())
}

/// The overlay keys `mkdir(parents=True)` must record as directories, the
/// target last: every component that is neither an overlay nor a real directory.
///
/// Each component is classified through the descriptor: any symlink raises
/// `PermissionError` instead of being shadowed by (or aliased under) an
/// in-memory tree.
fn overlay_dirs_to_create(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
) -> Result<Vec<String>, MountError> {
    let mut walk = ComponentWalk::new(ctx.mount_dir);
    let mut current = String::new();
    let mut to_create = Vec::new();

    for component in relative.split('/') {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(component);

        let current_vpath = format_child_path(ctx.mount_virtual, &current);
        // Stepped for every component, overlay-answered ones included, so the
        // descriptor stays level with the key (see [`ComponentWalk`]).
        let real = walk.step(component, &current_vpath)?;

        match state.get(&current) {
            Some(OverlayEntry::Directory { .. }) => {}
            Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => {
                return Err(MountError::io_err(
                    ErrorKind::NotADirectory,
                    "Not a directory",
                    &current_vpath,
                ));
            }
            Some(OverlayEntry::Deleted) => to_create.push(current.clone()),
            None => {
                match real {
                    // Already a real directory, so nothing to record.
                    RealTarget::Dir => continue,
                    RealTarget::Symlink => {
                        return Err(MountError::PathEscape {
                            virtual_path: current_vpath,
                        });
                    }
                    RealTarget::File => {
                        return Err(MountError::io_err(
                            ErrorKind::NotADirectory,
                            "Not a directory",
                            &current_vpath,
                        ));
                    }
                    RealTarget::Absent => {}
                }

                to_create.push(current.clone());
            }
        }
    }

    Ok(to_create)
}

/// Removes a file in the overlay by adding a tombstone.
fn unlink(
    state: &mut OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => {
            state.insert(relative.to_owned(), OverlayEntry::Deleted, ctx.memory_usage_limit)?;
            Ok(MontyObject::none())
        }
        Some(OverlayEntry::Directory { .. }) => {
            Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath))
        }
        Some(OverlayEntry::Deleted) => Err(MountError::not_found(vpath)),
        None => {
            // A delete is a write: the same symlink refusal applies. Tombstoning
            // a link's spelling would leave its target readable under the real
            // name — the aliasing the write policy exists to prevent.
            ensure_parent_exists(state, relative, ctx, vpath)?;
            let resolved = resolve_real(vpath, ctx)?;
            match classify_target(ctx.mount_dir, resolved.for_dir_op(), vpath)? {
                RealTarget::File => {
                    state.insert(relative.to_owned(), OverlayEntry::Deleted, ctx.memory_usage_limit)?;
                    Ok(MontyObject::none())
                }
                RealTarget::Dir => Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", vpath)),
                RealTarget::Symlink => Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                }),
                RealTarget::Absent => Err(MountError::not_found(vpath)),
            }
        }
    }
}

/// Removes an empty directory in the overlay by adding a tombstone.
fn rmdir(
    state: &mut OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    // Without this guard the root would tombstone in memory while writes to
    // its children kept succeeding — self-contradictory state the direct
    // backend refuses to enter.
    reject_mount_root(relative, vpath)?;
    match state.get(relative) {
        Some(OverlayEntry::Directory { .. }) => {
            if overlay_directory_has_children(state, relative) {
                return Err(MountError::io_err(
                    ErrorKind::DirectoryNotEmpty,
                    "Directory not empty",
                    vpath,
                ));
            }
            state.insert(relative.to_owned(), OverlayEntry::Deleted, ctx.memory_usage_limit)?;
            Ok(MontyObject::none())
        }
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => {
            Err(MountError::io_err(ErrorKind::NotADirectory, "Not a directory", vpath))
        }
        Some(OverlayEntry::Deleted) => Err(MountError::not_found(vpath)),
        None => {
            ensure_parent_exists(state, relative, ctx, vpath)?;
            let resolved = resolve_real(vpath, ctx)?;
            let rel = resolved.for_dir_op();
            if !host_is_dir(ctx.mount_dir, rel) {
                // Resolution only rules out symlinks, so a missing path still
                // arrives as `Ok` and must be told apart from one that exists
                // but is not a directory.
                return Err(if ctx.mount_dir.exists(rel) {
                    MountError::io_err(ErrorKind::NotADirectory, "Not a directory", vpath)
                } else {
                    MountError::not_found(vpath)
                });
            }
            if real_directory_has_visible_children(state, relative, ctx.mount_dir, resolved.for_dir_op(), vpath)? {
                return Err(MountError::io_err(
                    ErrorKind::DirectoryNotEmpty,
                    "Directory not empty",
                    vpath,
                ));
            }
            // Also check for overlay-only children that were written into this
            // real directory. Without this check, rmdir would succeed and orphan
            // the overlay entries.
            if overlay_directory_has_children(state, relative) {
                return Err(MountError::io_err(
                    ErrorKind::DirectoryNotEmpty,
                    "Directory not empty",
                    vpath,
                ));
            }
            state.insert(relative.to_owned(), OverlayEntry::Deleted, ctx.memory_usage_limit)?;
            Ok(MontyObject::none())
        }
    }
}

/// Returns whether an overlay directory has any visible non-deleted descendants.
fn overlay_directory_has_children(state: &OverlayState, relative: &str) -> bool {
    let prefix = directory_prefix(relative);
    state
        .prefix_iter(&prefix)
        .any(|(path, entry)| path != relative && !matches!(entry, OverlayEntry::Deleted))
}

/// Returns whether a real directory still has visible children after tombstones.
fn real_directory_has_visible_children(
    state: &OverlayState,
    relative: &str,
    dir: &Dir,
    rel: &str,
    vpath: &str,
) -> Result<bool, MountError> {
    let prefix = directory_prefix(relative);
    let entries = dir.read_dir(rel).map_err(|err| map_io(err, vpath))?;

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let child_rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}{name}")
        };

        if !matches!(state.get(&child_rel), Some(OverlayEntry::Deleted)) {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Returns the `stat()` result for an overlay or fallthrough path.
fn stat(state: &OverlayState, relative: &str, ctx: &MountContext<'_>, vpath: &str) -> Result<MontyObject, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::File(file)) => {
            let size = i64::try_from(file.content.len()).unwrap_or(i64::MAX);
            Ok(file_stat(0o644, size, file.mtime))
        }
        Some(OverlayEntry::RealFileRef(file_ref)) => {
            checked_ref_path(file_ref, ctx, vpath)?;
            Ok(file_stat(0o644, file_ref.size, file_ref.mtime))
        }
        Some(OverlayEntry::Directory { mtime }) => Ok(dir_stat(0o755, *mtime)),
        Some(OverlayEntry::Deleted) => Err(MountError::not_found(vpath)),
        None => {
            let target = resolve_real(vpath, ctx)?;
            host_stat(ctx.mount_dir, target.for_dir_op(), vpath)
        }
    }
}

/// Lists directory contents while merging overlay and real entries.
fn iterdir(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<MontyObject, MountError> {
    let host_dir_to_merge = real_dir_to_merge(state, relative, ctx, vpath)?;
    let prefix = directory_prefix(relative);
    let mut seen_names: AHashSet<String> = AHashSet::new();
    let mut entries = Vec::new();
    let budget = available_memory(state, ctx)?;
    let mut transient_usage = 0_u64;

    for (child_name, entry) in overlay_children(state, &prefix) {
        // Names are charged twice: once for the dedup set, once for the clone.
        transient_usage = transient_usage
            .saturating_add(as_u64(child_name.len().saturating_mul(2)))
            .saturating_add(LISTING_ENTRY_MEMORY_USAGE);
        budget.check(transient_usage)?;
        seen_names.insert(child_name.to_owned());

        if !matches!(entry, OverlayEntry::Deleted) {
            let child_path = format_child_path(vpath, child_name);
            transient_usage = transient_usage
                .saturating_add(as_u64(child_path.len()))
                .saturating_add(LISTING_ENTRY_MEMORY_USAGE);
            budget.check(transient_usage)?;
            entries.push(MontyObject::path(child_path));
        }
    }

    if let Some(host_dir) = host_dir_to_merge {
        let remaining = budget.shrink(transient_usage)?;
        let names = host_list_visible_dir_entries(ctx.mount_dir, &host_dir, vpath, remaining.halved())?;
        transient_usage = names.iter().fold(transient_usage, |usage, (name, _)| {
            usage
                .saturating_add(as_u64(name.len()))
                .saturating_add(LISTING_ENTRY_MEMORY_USAGE)
        });
        for (name, _) in names {
            if !seen_names.contains(&name) {
                let child_path = format_child_path(vpath, &name);
                transient_usage = transient_usage
                    .saturating_add(as_u64(child_path.len()))
                    .saturating_add(LISTING_ENTRY_MEMORY_USAGE);
                budget.check(transient_usage)?;
                entries.push(MontyObject::path(child_path));
            }
        }
    }

    Ok(MontyObject::list(entries))
}

/// The real directory, mount-relative, whose entries a listing of `relative`
/// merges; `None` when the overlay holds the directory itself.
///
/// Raises what listing `vpath` would: a missing or deleted path, a file, or a
/// real path reached through a symlink.
fn real_dir_to_merge(
    state: &OverlayState,
    relative: &str,
    ctx: &MountContext<'_>,
    vpath: &str,
) -> Result<Option<String>, MountError> {
    match state.get(relative) {
        Some(OverlayEntry::Directory { .. }) => Ok(None),
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => {
            Err(MountError::io_err(ErrorKind::NotADirectory, "Not a directory", vpath))
        }
        Some(OverlayEntry::Deleted) => Err(MountError::not_found(vpath)),
        None => match resolve_real(vpath, ctx) {
            Ok(target) if host_is_dir(ctx.mount_dir, target.for_dir_op()) => Ok(Some(target.for_dir_op().to_owned())),
            // `resolve_virtual_path` never touches the filesystem, so a missing
            // path arrives as `Ok` and must be told apart from a non-directory.
            Ok(target) if !ctx.mount_dir.exists(target.for_dir_op()) => Err(MountError::not_found(vpath)),
            Ok(_) => Err(MountError::io_err(ErrorKind::NotADirectory, "Not a directory", vpath)),
            Err(err) => Err(err),
        },
    }
}

/// Overlay entries directly inside the directory `prefix` names (see
/// [`directory_prefix`]), by name; deletions included, since they hide real entries.
fn overlay_children<'s>(state: &'s OverlayState, prefix: &'s str) -> impl Iterator<Item = (&'s str, &'s OverlayEntry)> {
    state.prefix_iter(prefix).filter_map(move |(path, entry)| {
        let rest = &path[prefix.len()..];
        (!rest.is_empty() && !rest.contains('/')).then_some((rest, entry))
    })
}

/// Renames a path within the overlay, lazily referencing real files when needed.
///
/// Validates destination type compatibility to match real filesystem semantics:
/// - file → existing directory raises `IsADirectoryError`
/// - directory → existing file raises `NotADirectoryError`
/// - directory → its own descendant raises `OSError` (invalid argument)
fn rename(
    state: &mut OverlayState,
    src_vpath: &str,
    dst_vpath: &str,
    ctx: &MountContext<'_>,
) -> Result<MontyObject, MountError> {
    let src_rel = relative_path(src_vpath, ctx)?;
    let dst_rel = relative_path(dst_vpath, ctx)?;

    // The mount root has no name inside the mount. The descriptor would refuse,
    // but the overlay commits its in-memory plan first, so it has to refuse too
    // or the two backends disagree.
    reject_mount_root(&src_rel, src_vpath)?;
    reject_mount_root(&dst_rel, dst_vpath)?;

    ensure_parent_exists(state, &dst_rel, ctx, dst_vpath)?;

    // The destination's own name must not be a symlink either: an overlay entry
    // under it would shadow the link and alias it against its target.
    if state.get(&dst_rel).is_none() {
        resolve_real(dst_vpath, ctx)?;
    }

    // The source is a write path too — it ends up tombstoned — so its parent
    // chain is checked here and its final component by `resolve_real` below.
    // A symlink anywhere in either is refused, as it is for `unlink`.
    ensure_parent_exists(state, &src_rel, ctx, src_vpath)?;

    // Establish source existence before classifying its type: a missing real
    // path would otherwise look like a file and could fail destination checks.
    let src_exists = match state.get(&src_rel) {
        Some(OverlayEntry::Deleted) => false,
        Some(_) => true,
        None => ctx.mount_dir.exists(resolve_real(src_vpath, ctx)?.for_dir_op()),
    };
    if !src_exists {
        return Err(MountError::not_found(src_vpath));
    }

    // POSIX makes `rename(x, x)` a no-op once `x` is known to exist.
    if src_rel == dst_rel {
        return Ok(MontyObject::none());
    }

    // Determine whether the source is a directory before removing it from state,
    // so that validation checks below don't lose the entry on failure.
    let src_is_dir = match state.get(&src_rel) {
        Some(OverlayEntry::Directory { .. }) => true,
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => false,
        Some(OverlayEntry::Deleted) => return Err(MountError::not_found(src_vpath)),
        // `resolve_real` refuses a symlinked source here, so every check below
        // sees a path where `stat` and `lstat` agree.
        None => host_is_dir(ctx.mount_dir, resolve_real(src_vpath, ctx)?.for_dir_op()),
    };

    reject_rename_type_mismatch(state, &dst_rel, src_is_dir, ctx, dst_vpath)?;

    // Renaming a directory onto an existing non-empty directory must fail,
    // matching POSIX/CPython semantics.
    if src_is_dir {
        reject_rename_onto_nonempty_dir(state, &dst_rel, ctx, dst_vpath)?;
    }

    // Reject renaming a directory into its own descendant before building the
    // atomic overlay update plan.
    if src_is_dir {
        let src_prefix = format!("{src_rel}/");
        if dst_rel.starts_with(&src_prefix) {
            return Err(MountError::io_err(
                ErrorKind::InvalidInput,
                "Invalid argument",
                src_vpath,
            ));
        }
    }

    let source_is_overlay = state.get(&src_rel).is_some();
    let real_source_entry = if source_is_overlay {
        None
    } else {
        let target = resolve_real(src_vpath, ctx)?;
        let rel = target.for_dir_op();
        let entry = match classify_target(ctx.mount_dir, rel, src_vpath)? {
            // `None` here means it stopped being a plain file between the two
            // lookups — a special file, or gone.
            RealTarget::File => OverlayFileRef::from_relative(ctx.mount_dir, rel)
                .map(OverlayEntry::RealFileRef)
                .ok_or_else(|| MountError::not_found(src_vpath))?,
            RealTarget::Dir => OverlayEntry::Directory {
                mtime: host_dir_mtime(ctx.mount_dir, rel),
            },
            // A link raced in behind `resolve_real` gets the refusal it would
            // have got there, not the `FileNotFoundError` of a missing path.
            RealTarget::Symlink => {
                return Err(MountError::PathEscape {
                    virtual_path: src_vpath.to_owned(),
                });
            }
            RealTarget::Absent => return Err(MountError::not_found(src_vpath)),
        };
        Some(entry)
    };

    let source_entry = state
        .get(&src_rel)
        .or(real_source_entry.as_ref())
        .expect("rename source was resolved above");
    let mut overlay_moves = Vec::new();
    let mut real_moves = Vec::new();

    if src_is_dir {
        let src_prefix = format!("{src_rel}/");
        let dst_prefix = format!("{dst_rel}/");
        // Each descendant's plan holds the old key twice (child_keys + handled_keys)
        // and its new destination key, plus per-entry container overhead.
        let plan_usage = state.prefix_iter(&src_prefix).fold(0_u64, |usage, (key, _)| {
            let suffix_len = key.len().saturating_sub(src_prefix.len());
            usage
                .saturating_add(as_u64(key.len().saturating_mul(2)))
                .saturating_add(as_u64(dst_prefix.len().saturating_add(suffix_len)))
                .saturating_add(ENTRY_MEMORY_USAGE)
        });
        let remaining = available_memory(state, ctx)?.shrink(plan_usage)?;
        let child_keys: Vec<String> = state.prefix_iter(&src_prefix).map(|(key, _)| key.to_owned()).collect();
        let handled_keys: AHashSet<String> = child_keys.iter().cloned().collect();

        for key in child_keys {
            let new_key = format!("{dst_prefix}{}", &key[src_prefix.len()..]);
            overlay_moves.push((key, new_key));
        }

        if let Ok(target) = resolve_real(src_vpath, ctx)
            && host_is_dir(ctx.mount_dir, target.for_dir_op())
        {
            let real_children = match collect_real_descendants(
                ctx.mount_dir,
                target.for_dir_op(),
                &src_prefix,
                state,
                &handled_keys,
                src_vpath,
                remaining,
            ) {
                Ok(children) => children,
                // Lookup failures degrade to "no real children" (the host may
                // have removed them mid-plan), but resource errors, refusals
                // and unrepresentable names must fail the rename rather than
                // silently shrink it.
                Err(error) => match &error {
                    MountError::MemoryUsageLimitExceeded(_) | MountError::PathEscape { .. } => return Err(error),
                    MountError::Io(io_error, _) if io_error.kind() == ErrorKind::InvalidData => {
                        return Err(error);
                    }
                    _ => Vec::new(),
                },
            };
            for (old_rel, child_entry) in real_children {
                let new_rel = format!("{dst_prefix}{}", old_rel.strip_prefix(&src_prefix).unwrap_or(&old_rel));
                real_moves.push((old_rel, new_rel, child_entry));
            }
        }
    }

    let deleted = OverlayEntry::Deleted;
    let mut replacements = vec![(src_rel.as_str(), &deleted), (dst_rel.as_str(), source_entry)];
    for (old_rel, new_rel) in &overlay_moves {
        replacements.push((old_rel, &deleted));
        replacements.push((new_rel, state.get(old_rel).expect("overlay descendant still exists")));
    }
    for (old_rel, new_rel, entry) in &real_moves {
        replacements.push((old_rel, &deleted));
        replacements.push((new_rel, entry));
    }
    state.check_replacements(replacements, ctx.memory_usage_limit)?;

    let entry = if source_is_overlay {
        state.remove(&src_rel).expect("overlay rename source still exists")
    } else {
        real_source_entry.expect("real rename source was captured")
    };
    let descendants: Vec<(String, String, OverlayEntry)> = overlay_moves
        .into_iter()
        .map(|(old_rel, new_rel)| {
            let entry = state.remove(&old_rel).expect("overlay rename descendant still exists");
            (old_rel, new_rel, entry)
        })
        .chain(real_moves)
        .collect();

    state.insert_unchecked(src_rel, OverlayEntry::Deleted);
    state.insert_unchecked(dst_rel, entry);

    for (old_rel, new_rel, child) in descendants {
        state.insert_unchecked(old_rel, OverlayEntry::Deleted);
        state.insert_unchecked(new_rel, child);
    }

    Ok(MontyObject::none())
}

/// Refuses to rename or remove the mount root, which has no name inside the
/// mount — matching the direct backend's guard, since the overlay commits its
/// in-memory plan before any descriptor could refuse.
fn reject_mount_root(relative: &str, vpath: &str) -> Result<(), MountError> {
    if relative.is_empty() {
        Err(MountError::PathEscape {
            virtual_path: vpath.to_owned(),
        })
    } else {
        Ok(())
    }
}

/// Rejects rename when the source and destination types are incompatible.
///
/// Matches real filesystem semantics:
/// - renaming a non-directory onto an existing directory → `IsADirectoryError`
/// - renaming a directory onto an existing non-directory → `NotADirectoryError`
fn reject_rename_type_mismatch(
    state: &OverlayState,
    dst_rel: &str,
    src_is_dir: bool,
    ctx: &MountContext<'_>,
    dst_vpath: &str,
) -> Result<(), MountError> {
    let dst_is_dir = match state.get(dst_rel) {
        Some(OverlayEntry::Directory { .. }) => Some(true),
        Some(OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => Some(false),
        // A tombstone means the destination is gone, whatever the host still
        // has beneath it — reading through it would refuse a rename onto a
        // path `exists()` already reports as `False`.
        Some(OverlayEntry::Deleted) => None,
        None => match resolve_virtual_path(dst_vpath, ctx.mount_virtual) {
            Ok(target) if host_is_dir(ctx.mount_dir, target.for_dir_op()) => Some(true),
            Ok(target) if ctx.mount_dir.exists(target.for_dir_op()) => Some(false),
            _ => None,
        },
    };

    match dst_is_dir {
        Some(true) if !src_is_dir => Err(MountError::io_err(ErrorKind::IsADirectory, "Is a directory", dst_vpath)),
        Some(false) if src_is_dir => Err(MountError::io_err(
            ErrorKind::NotADirectory,
            "Not a directory",
            dst_vpath,
        )),
        _ => Ok(()),
    }
}

/// Rejects renaming a directory onto an existing non-empty directory.
///
/// Matches POSIX semantics: `rename(src_dir, dst_dir)` only succeeds when
/// `dst_dir` is empty. Checks both overlay children and real filesystem
/// children, reusing the same helpers as `rmdir`.
fn reject_rename_onto_nonempty_dir(
    state: &OverlayState,
    dst_rel: &str,
    ctx: &MountContext<'_>,
    dst_vpath: &str,
) -> Result<(), MountError> {
    let dst_is_dir = match state.get(dst_rel) {
        Some(OverlayEntry::Directory { .. }) => true,
        Some(OverlayEntry::Deleted | OverlayEntry::File(_) | OverlayEntry::RealFileRef(_)) => return Ok(()),
        None => match resolve_virtual_path(dst_vpath, ctx.mount_virtual) {
            Ok(target) if host_is_dir(ctx.mount_dir, target.for_dir_op()) => true,
            _ => return Ok(()),
        },
    };

    if !dst_is_dir {
        return Ok(());
    }

    if overlay_directory_has_children(state, dst_rel) {
        return Err(MountError::io_err(
            ErrorKind::DirectoryNotEmpty,
            "Directory not empty",
            dst_vpath,
        ));
    }
    if let Ok(target) = resolve_virtual_path(dst_vpath, ctx.mount_virtual)
        && host_is_dir(ctx.mount_dir, target.for_dir_op())
        && real_directory_has_visible_children(state, dst_rel, ctx.mount_dir, target.for_dir_op(), dst_vpath)?
    {
        return Err(MountError::io_err(
            ErrorKind::DirectoryNotEmpty,
            "Directory not empty",
            dst_vpath,
        ));
    }

    Ok(())
}

/// Recursively collects real descendants that should follow an overlay rename.
///
/// Each captured entry is charged for its key, its relative path, and
/// [`REAL_DESCENDANT_MEMORY_USAGE`] of container overhead against `budget`.
/// A descendant whose name is not valid UTF-8 fails the collection (and so the
/// rename) with `OSError`: overlay keys are `String`s, so such an entry cannot
/// follow the move and must not be silently dropped.
fn collect_real_descendants(
    dir: &Dir,
    root_rel: &str,
    prefix: &str,
    state: &OverlayState,
    already_handled: &AHashSet<String>,
    vpath: &str,
    budget: MemoryBudget,
) -> Result<Vec<(String, OverlayEntry)>, MountError> {
    let mut result = Vec::new();
    let mut dirs = vec![(root_rel.to_owned(), prefix.to_owned())];
    let mut memory_usage = as_u64(root_rel.len().saturating_add(prefix.len()));

    while let Some((current_rel, rel_prefix)) = dirs.pop() {
        let entries = dir.read_dir(&current_rel).map_err(|error| map_io(error, vpath))?;
        for entry in entries {
            let entry = entry.map_err(|error| map_io(error, vpath))?;
            let name = entry.file_name();
            // A non-UTF-8 name has no overlay-key representation, so the entry
            // cannot follow the rename. Refuse the whole operation: a lossy key
            // would look up a path that does not exist, silently leaving the
            // file behind in a directory the overlay then claims is deleted.
            let Some(name) = name.to_str() else {
                return Err(MountError::io_err(
                    ErrorKind::InvalidData,
                    "directory contains an entry with a non-UTF-8 name",
                    vpath,
                ));
            };
            let rel_key = format!("{rel_prefix}{name}");

            if state.get(&rel_key).is_some() || already_handled.contains(&rel_key) {
                continue;
            }

            let file_type = entry
                .file_type()
                .map_err(|error| MountError::Io(error, vpath.to_owned()))?;
            // The mode refuses symlinks, so one here can be neither captured
            // (that resolves the target) nor moved as itself. Refusing the
            // whole rename is the coherent answer, as for a non-UTF-8 name.
            if file_type.is_symlink() {
                return Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                });
            }
            let child_rel = join_mount_relative(&current_rel, name);
            if file_type.is_file() {
                // `None` means it stopped being a plain file since the entry
                // was read. Skipping is safe even if it became a link: reads
                // through one are refused, so it is reachable by neither name.
                if let Some(file_ref) = OverlayFileRef::from_relative(dir, &child_rel) {
                    memory_usage = memory_usage
                        .saturating_add(as_u64(rel_key.len()))
                        .saturating_add(as_u64(file_ref.relative.len()))
                        .saturating_add(REAL_DESCENDANT_MEMORY_USAGE);
                    budget.check(memory_usage)?;
                    result.push((rel_key, OverlayEntry::RealFileRef(file_ref)));
                }
            } else if file_type.is_dir() {
                // Directory keys are charged twice: the result entry and the
                // recursion-queue prefix.
                memory_usage = memory_usage
                    .saturating_add(as_u64(rel_key.len().saturating_mul(2)))
                    .saturating_add(as_u64(child_rel.len()))
                    .saturating_add(REAL_DESCENDANT_MEMORY_USAGE);
                budget.check(memory_usage)?;
                result.push((
                    rel_key.clone(),
                    OverlayEntry::Directory {
                        mtime: host_dir_mtime(dir, &child_rel),
                    },
                ));
                dirs.push((child_rel, format!("{rel_key}/")));
            }
        }
    }

    Ok(result)
}

/// Resolves a real host path for an overlay fallthrough lookup.
///
/// Path *policy* rejections (null bytes, drive segments, symlinks) always
/// raise, as they do in direct mode and CPython. A failed host *lookup* is
/// governed by `on_failure`: only a genuinely absent path is `Missing`.
fn resolve_real_path_state(
    vpath: &str,
    ctx: &MountContext<'_>,
    on_failure: OnLookupFailure,
) -> Result<RealPathState, MountError> {
    let target = match resolve_real(vpath, ctx) {
        Ok(target) => target,
        // To a predicate an unusable path is indistinguishable from a missing
        // one, which is the point: raising would confirm there is something
        // there to refuse. `Propagate` callers must still see the real error —
        // resolution now touches the filesystem, so a denied directory reaches
        // here, and reporting it as absent is what this once got wrong.
        Err(_) if matches!(on_failure, OnLookupFailure::Missing) => return Ok(RealPathState::Missing),
        Err(err) => return Err(err),
    };
    let rel = target.for_dir_op();
    // `resolve_real` refused every symlink in the path, so following costs
    // nothing: there is none left to follow.
    match ctx.mount_dir.metadata(rel) {
        Ok(_) => Ok(RealPathState::Present(rel.to_owned())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(RealPathState::Missing),
        Err(_) if matches!(on_failure, OnLookupFailure::Missing) => Ok(RealPathState::Missing),
        Err(err) => Err(map_io(err, vpath)),
    }
}

/// What a caller wants done with a host lookup that failed for a reason other
/// than the path being absent — a permission error, say.
#[derive(Clone, Copy)]
enum OnLookupFailure {
    /// Treat as absent. `pathlib` predicates answer `False` rather than raise,
    /// which also keeps out-of-mount paths unobservable.
    Missing,
    /// Report it, as a direct mount would. Collapsing it made `open` say
    /// `FileNotFoundError` for a denied file, and let `append` create an
    /// overlay entry shadowing a real file it could not see.
    Propagate,
}

/// Result of resolving a real fallthrough path for overlay queries.
enum RealPathState {
    /// The path exists; the payload is its mount-relative form.
    Present(String),
    /// The path should behave as nonexistent.
    Missing,
}

/// What a *write*-path lookup found on the real filesystem at a mount-relative
/// path. Symlinks are surfaced, never resolved: overlay writes refuse them.
enum RealTarget {
    /// A directory.
    Dir,
    /// A non-directory, non-symlink entry.
    File,
    /// A symlink of any kind — its target is deliberately not examined.
    Symlink,
    /// Nothing there.
    Absent,
}

/// Classifies a mount-relative path one component at a time, descending a
/// descriptor as it goes.
///
/// Every lookup then names a single component, so a walk costs one resolution
/// step per level. Re-spelling a longer prefix each time makes it quadratic
/// wherever `cap-std` has no `openat2` and resolves component-by-component in
/// userspace itself (macOS, Windows, pre-5.6 Linux) — at 300 levels, ~45k
/// steps rather than ~600. Callers walking overlay keys alongside host state
/// should [`step`](Self::step) every component, including ones the overlay
/// already answers, so the descriptor stays level with the key.
struct ComponentWalk<'d> {
    /// The mount root, used until the first descent.
    root: &'d Dir,
    /// Deepest directory opened so far; `None` while still at the root.
    current: Option<Dir>,
    /// Set once a component is missing: nothing below one can exist, so every
    /// remaining component answers `Absent` without a syscall.
    exhausted: bool,
}

impl<'d> ComponentWalk<'d> {
    fn new(root: &'d Dir) -> Self {
        Self {
            root,
            current: None,
            exhausted: false,
        }
    }

    /// Classifies `component` where the walk stands, descending into it when it
    /// is a directory so the next call is single-component too.
    ///
    /// Only a directory continues the walk: nothing is reachable below a file,
    /// every caller refuses a symlink, and absence ends it.
    ///
    /// The descent follows, so a directory swapped to a symlink between the two
    /// lookups is descended through rather than refused — a bounded in-mount
    /// window, and the same one [`resolve_real`] documents and tolerates.
    fn step(&mut self, component: &str, vpath: &str) -> Result<RealTarget, MountError> {
        if self.exhausted {
            return Ok(RealTarget::Absent);
        }
        let target = classify_target(self.here(), component, vpath)?;
        if matches!(target, RealTarget::Dir) {
            // Bound before the match so the borrow of `self` ends here.
            let opened = self.here().open_dir(component);
            match opened {
                Ok(next) => self.current = Some(next),
                // Raced away between the two lookups. Reported as `Absent`,
                // not the stale `Dir`: a caller told `Dir` records nothing
                // for the component, and would then hang descendants under a
                // parent that no longer exists anywhere.
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    self.exhausted = true;
                    return Ok(RealTarget::Absent);
                }
                Err(err) => return Err(map_io(err, vpath)),
            }
        } else {
            self.exhausted = true;
        }
        Ok(target)
    }

    /// The directory the next lookup is relative to.
    fn here(&self) -> &Dir {
        self.current.as_ref().unwrap_or(self.root)
    }
}

/// Classifies what sits at `rel` with one `lstat`, never resolving a symlink —
/// so the `Symlink` every caller refuses leaks nothing about its target.
fn classify_target(dir: &Dir, rel: &str, vpath: &str) -> Result<RealTarget, MountError> {
    match dir.symlink_metadata(rel) {
        Ok(meta) if meta.is_symlink() => Ok(RealTarget::Symlink),
        Ok(meta) if meta.is_dir() => Ok(RealTarget::Dir),
        Ok(_) => Ok(RealTarget::File),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(RealTarget::Absent),
        // An escaping symlink earlier in the walk fails here; `map_io` turns
        // cap-std's synthetic denial into `PathEscape`.
        Err(err) => Err(map_io(err, vpath)),
    }
}

/// Returns the prefix used to scan direct children of `relative`.
fn directory_prefix(relative: &str) -> String {
    if relative.is_empty() {
        String::new()
    } else {
        format!("{relative}/")
    }
}
