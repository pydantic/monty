//! Direct host-backed filesystem behavior for read-write and read-only mounts.
//!
//! This backend maps a sandbox path to a mount-relative path and calls the
//! corresponding operation on the mount's descriptor. Confinement is structural:
//! there is no host path to validate, because nothing is ever resolved from the
//! filesystem root.

use cap_std::fs::Dir;
use monty_types::{FileMode, MontyObject, normalize_virtual_path, scan::EntryInfo};

use super::{
    common::{
        DIRECTORY_WRITE_BYTES, MemoryBudget, MountContext, PathInfo, check_write_limit, commit_write_bytes,
        host_append_bytes, host_append_text, host_create_exclusive, host_is_dir, host_is_file, host_iterdir,
        host_list_visible_dir_entries, host_mkdir, host_read_bytes, host_read_text, host_rmdir, host_stat, host_unlink,
        host_write_bytes, host_write_bytes_at, host_write_text, map_io, open_for_write, reject_non_regular,
    },
    dispatch::{FsRequest, file_handle_result},
    error::MountError,
    path_security::{MountRelativePath, resolve_virtual_path},
};

/// Executes a parsed filesystem request directly against the host filesystem.
///
/// This backend never retains payloads (they stream to disk), so the owned
/// request is simply borrowed from and dropped when the operation finishes.
pub(super) fn execute(request: FsRequest, ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    match request {
        FsRequest::Exists { path } => bool_query(&path, ctx, |dir, rel| dir.exists(rel)),
        FsRequest::IsFile { path } => bool_query(&path, ctx, host_is_file),
        FsRequest::IsDir { path } => bool_query(&path, ctx, host_is_dir),
        FsRequest::IsSymlink { path } => bool_query(&path, ctx, |dir, rel| {
            dir.symlink_metadata(rel).is_ok_and(|meta| meta.is_symlink())
        }),
        FsRequest::ReadText { path } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            host_read_text(
                ctx.mount_dir,
                target.for_dir_op(),
                &path,
                MemoryBudget::full(ctx.memory_usage_limit),
            )
        }
        FsRequest::ReadBytes { path } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            host_read_bytes(
                ctx.mount_dir,
                target.for_dir_op(),
                &path,
                MemoryBudget::full(ctx.memory_usage_limit),
            )
        }
        FsRequest::WriteText { path, data } => write_text(&path, &data, ctx),
        FsRequest::WriteBytes { path, data } => write_bytes(&path, &data, ctx),
        FsRequest::AppendText { path, data } => append_text(&path, &data, ctx),
        FsRequest::AppendBytes { path, data } => append_bytes(&path, &data, ctx),
        FsRequest::WriteBytesAt { path, offset, data } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            host_write_bytes_at(ctx, target.for_dir_op(), offset, &data, &path)
        }
        FsRequest::Mkdir {
            path,
            parents,
            exist_ok,
        } => mkdir(&path, parents, exist_ok, ctx),
        FsRequest::Unlink { path } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            host_unlink(ctx.mount_dir, target.for_dir_op(), &path)
        }
        FsRequest::Rmdir { path } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            reject_mount_root(&target, &path)?;
            host_rmdir(ctx.mount_dir, target.for_dir_op(), &path)
        }
        FsRequest::Iterdir { path } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            host_iterdir(
                ctx.mount_dir,
                target.for_dir_op(),
                &path,
                MemoryBudget::full(ctx.memory_usage_limit),
                ctx.deadline,
            )
        }
        FsRequest::Stat { path } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            host_stat(ctx.mount_dir, target.for_dir_op(), &path)
        }
        FsRequest::Rename { src, dst } => rename(&src, &dst, ctx).map_err(|err| err.for_rename(&src, &dst)),
        FsRequest::Resolve { path } | FsRequest::Absolute { path } => {
            Ok(MontyObject::path(normalize_virtual_path(&path).into_owned()))
        }
        FsRequest::CreateExclusive {
            path,
            mode,
            permissions,
        } => {
            let target = resolve_virtual_path(&path, ctx.mount_virtual)?;
            check_write_limit(0, ctx)?;
            host_create_exclusive(ctx.mount_dir, target.for_dir_op(), permissions, &path)?;
            Ok(file_handle_result(&path, mode))
        }
        FsRequest::Open { path, mode } => open(&path, mode, ctx),
    }
}

/// Answers the four path predicates for a directory scan in one resolution,
/// as [`bool_query`] would answer each.
pub(super) fn path_info(path: &str, ctx: &MountContext<'_>) -> Result<PathInfo, MountError> {
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    Ok(PathInfo::from_host(ctx.mount_dir, target.for_dir_op()))
}

/// Lists the directory `path` for a scan, describing each entry as
/// [`path_info`] on it would, from the listing alone, within what is left of
/// the scan's `budget`.
pub(super) fn scan_list(
    path: &str,
    ctx: &MountContext<'_>,
    budget: MemoryBudget,
) -> Result<Vec<(String, EntryInfo)>, MountError> {
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    host_list_visible_dir_entries(ctx.mount_dir, target.for_dir_op(), path, budget, ctx.deadline)
}

/// Performs the open-time effect for `open()` and returns the file handle.
///
/// The effect depends on the [`FileMode`]: read modes only check the file
/// exists; write modes truncate or create an empty file; append modes create the
/// file if missing without disturbing existing content. The host keeps no handle
/// open — this single call opens, acts, and closes.
fn open(path: &str, mode: FileMode, ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    let rel = target.for_dir_op();
    match mode {
        FileMode::Read(_) | FileMode::ReadUpdate(_) => {
            // Surface a missing file as `FileNotFoundError` before the mode's
            // effect applies.
            ctx.mount_dir.metadata(rel).map_err(|err| map_io(err, path))?;
            reject_non_regular(ctx.mount_dir, rel, path)?;
        }
        FileMode::Write(_) | FileMode::WriteUpdate(_) => {
            check_write_limit(0, ctx)?;
            let file = open_for_write(ctx.mount_dir, rel, mode.readable(), path)?;
            drop(file);
            commit_write_bytes(0, ctx);
        }
        FileMode::Append(_) | FileMode::AppendUpdate(_) => {
            host_append_bytes(ctx.mount_dir, rel, &[], path)?;
        }
    }
    Ok(file_handle_result(path, mode))
}

/// Answers a `pathlib` boolean query.
///
/// A path leaving the mount simply fails to resolve against the descriptor and
/// answers `false`, which is what keeps out-of-mount files unobservable. A path
/// belonging to no mount never reaches here — `MountTable` returns those as
/// `NotHandled` before dispatch.
fn bool_query(
    path: &str,
    ctx: &MountContext<'_>,
    query: impl Fn(&Dir, &str) -> bool,
) -> Result<MontyObject, MountError> {
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    Ok(MontyObject::bool(query(ctx.mount_dir, target.for_dir_op())))
}

/// Writes text after validating quota.
fn write_text(path: &str, data: &str, ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    check_write_limit(data.len(), ctx)?;
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    let result = host_write_text(ctx.mount_dir, target.for_dir_op(), data, path)?;
    commit_write_bytes(data.len(), ctx);
    Ok(result)
}

/// Writes bytes after validating quota.
fn write_bytes(path: &str, data: &[u8], ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    check_write_limit(data.len(), ctx)?;
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    let result = host_write_bytes(ctx.mount_dir, target.for_dir_op(), data, path)?;
    commit_write_bytes(data.len(), ctx);
    Ok(result)
}

/// Appends text after validating quota.
fn append_text(path: &str, data: &str, ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    check_write_limit(data.len(), ctx)?;
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    let result = host_append_text(ctx.mount_dir, target.for_dir_op(), data, path)?;
    commit_write_bytes(data.len(), ctx);
    Ok(result)
}

/// Appends bytes after validating quota.
fn append_bytes(path: &str, data: &[u8], ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    check_write_limit(data.len(), ctx)?;
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    let result = host_append_bytes(ctx.mount_dir, target.for_dir_op(), data, path)?;
    commit_write_bytes(data.len(), ctx);
    Ok(result)
}

/// Creates a directory, using `create_dir_all` only when `parents` is set.
///
/// Each directory it will create, parents included, costs [`DIRECTORY_WRITE_BYTES`]:
/// the total is checked before anything is created and charged once it succeeds.
fn mkdir(path: &str, parents: bool, exist_ok: bool, ctx: &mut MountContext<'_>) -> Result<MontyObject, MountError> {
    let target = resolve_virtual_path(path, ctx.mount_virtual)?;
    let rel = target.for_dir_op();
    let charge = if ctx.write_bytes_limit.is_some() {
        missing_dirs(ctx.mount_dir, rel, parents).saturating_mul(DIRECTORY_WRITE_BYTES)
    } else {
        0
    };
    check_write_limit(charge, ctx)?;
    let result = host_mkdir(ctx.mount_dir, rel, parents, exist_ok, path)?;
    commit_write_bytes(charge, ctx);
    Ok(result)
}

/// How many directories `mkdir` would create at `rel`: with `parents`, every
/// component from the shortest absent prefix on; without, the target if absent.
///
/// The last component is not followed, so a dangling symlink counts as present
/// and `mkdir` reports `FileExistsError` rather than charging for it.
fn missing_dirs(dir: &Dir, rel: &str, parents: bool) -> usize {
    let absent = |prefix: &str| dir.symlink_metadata(prefix).is_err();
    if parents {
        let components: Vec<&str> = rel.split('/').collect();
        (1..=components.len())
            .find(|&n| absent(&components[..n].join("/")))
            .map_or(0, |n| components.len() + 1 - n)
    } else {
        usize::from(absent(rel))
    }
}

/// Renames an entry within the same mount.
///
/// Both ends resolve against the same descriptor, so neither can name anything
/// outside it and the operation itself is a single `renameat`.
fn rename(src: &str, dst: &str, ctx: &MountContext<'_>) -> Result<MontyObject, MountError> {
    let src_target = resolve_virtual_path(src, ctx.mount_virtual)?;
    let dst_target = resolve_virtual_path(dst, ctx.mount_virtual)?;
    reject_mount_root(&src_target, src)?;
    reject_mount_root(&dst_target, dst)?;

    ctx.mount_dir
        .rename(src_target.for_dir_op(), ctx.mount_dir, dst_target.for_dir_op())
        .map_err(|err| map_io(err, src))?;
    Ok(MontyObject::none())
}

/// Refuses to rename or remove the mount root itself, which has no name inside
/// the mount. An explicit guard gives every platform and mount mode the same
/// `PermissionError`, instead of whatever errno the OS picks for `"."`.
fn reject_mount_root(target: &MountRelativePath, vpath: &str) -> Result<(), MountError> {
    if target.is_mount_root() {
        Err(MountError::PathEscape {
            virtual_path: vpath.to_owned(),
        })
    } else {
        Ok(())
    }
}
