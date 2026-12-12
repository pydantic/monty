//! Typed dispatch for filesystem OS calls.
//!
//! The mount table projects an [`OsFunctionCall`](crate::os::OsFunctionCall)
//! into [`FsRequest`] (an owned projection of the call's typed args). From
//! that point onward the backends operate on semantic requests with typed
//! fields rather than re-parsing `MontyObject` arrays or walking kwargs.
//! Ownership matters: write payloads are *moved* through here so overlay
//! storage can retain them without a copy.

use monty_types::{
    FileMode, MontyFileHandle, MontyObject, MontyPath, OsFunctionCall, normalize_virtual_path, scan::EntryInfo,
};

use super::{
    common::{MemoryBudget, MountContext, PathInfo},
    direct,
    error::MountError,
    mount_mode::MountMode,
    overlay,
};

/// Parsed filesystem request passed to the direct or overlay backend.
#[derive(Debug)]
pub(super) enum FsRequest {
    /// `Path.exists()`
    Exists { path: MontyPath },
    /// `Path.is_file()`
    IsFile { path: MontyPath },
    /// `Path.is_dir()`
    IsDir { path: MontyPath },
    /// `Path.is_symlink()`
    IsSymlink { path: MontyPath },
    /// `Path.read_text()`
    ReadText { path: MontyPath },
    /// `Path.read_bytes()`
    ReadBytes { path: MontyPath },
    /// `Path.write_text(data)`
    WriteText { path: MontyPath, data: String },
    /// `Path.write_bytes(data)`
    WriteBytes { path: MontyPath, data: Vec<u8> },
    /// `Path.append_text(data)`
    AppendText { path: MontyPath, data: String },
    /// `Path.append_bytes(data)`
    AppendBytes { path: MontyPath, data: Vec<u8> },
    /// Overwrite an existing file at a byte offset.
    WriteBytesAt {
        path: MontyPath,
        offset: u64,
        data: Vec<u8>,
    },
    /// `Path.mkdir(parents=..., exist_ok=...)`
    Mkdir {
        /// Target path.
        path: MontyPath,
        /// Whether to create missing parents.
        parents: bool,
        /// Whether existing targets should be accepted.
        exist_ok: bool,
    },
    /// `Path.unlink()`
    Unlink { path: MontyPath },
    /// `Path.rmdir()`
    Rmdir { path: MontyPath },
    /// `Path.iterdir()`
    Iterdir { path: MontyPath },
    /// `Path.stat()`
    Stat { path: MontyPath },
    /// `Path.rename(dst)`
    Rename { src: MontyPath, dst: MontyPath },
    /// `Path.resolve()`
    Resolve { path: MontyPath },
    /// `Path.absolute()`
    Absolute { path: MontyPath },
    /// Create an empty file only when the pathname is unoccupied.
    CreateExclusive {
        path: MontyPath,
        mode: FileMode,
        permissions: u32,
    },
    /// `open(path, mode)` returns a handle after the host performs its open-time effect.
    Open {
        /// Target path.
        path: MontyPath,
        /// Parsed `open()` mode.
        mode: FileMode,
    },
}

impl FsRequest {
    /// Returns the request's primary path for error reporting.
    #[must_use]
    pub fn primary_path(&self) -> &str {
        match self {
            Self::Exists { path }
            | Self::IsFile { path }
            | Self::IsDir { path }
            | Self::IsSymlink { path }
            | Self::ReadText { path }
            | Self::ReadBytes { path }
            | Self::WriteText { path, .. }
            | Self::WriteBytes { path, .. }
            | Self::AppendText { path, .. }
            | Self::AppendBytes { path, .. }
            | Self::WriteBytesAt { path, .. }
            | Self::Mkdir { path, .. }
            | Self::Unlink { path }
            | Self::Rmdir { path }
            | Self::Iterdir { path }
            | Self::Stat { path }
            | Self::Resolve { path }
            | Self::Absolute { path }
            | Self::Open { path, .. }
            | Self::CreateExclusive { path, .. }
            | Self::Rename { src: path, .. } => path,
        }
    }

    /// Returns whether the request mutates filesystem state.
    ///
    /// This is the read-only-mount gate (see [`execute`]). For `Open` it is
    /// mode-aware: `w`/`w+`/`a`/`a+` write (truncate or create), while pure
    /// `r`/`r+` only need read access.
    #[must_use]
    pub fn is_write(&self) -> bool {
        match self {
            Self::WriteText { .. }
            | Self::WriteBytes { .. }
            | Self::AppendText { .. }
            | Self::AppendBytes { .. }
            | Self::WriteBytesAt { .. }
            | Self::Mkdir { .. }
            | Self::CreateExclusive { .. }
            | Self::Unlink { .. }
            | Self::Rmdir { .. }
            | Self::Rename { .. } => true,
            Self::Open { mode, .. } => mode.create(),
            _ => false,
        }
    }
}

/// Consumes an [`OsFunctionCall`] into a typed [`FsRequest`], moving write
/// payloads rather than copying them.
///
/// This is a trivial 1:1 mapping — every field is already typed on the
/// caller side (no `MontyObject` introspection, no kwarg walks, no mode
/// reparse), so the function is infallible. Non-FS variants never reach here
/// — they have no [`OsFunctionCall::fs_primary_path`] to route on — and panic
/// the catch-all arm if they slip through.
pub(super) fn fs_request_from_call(call: OsFunctionCall) -> FsRequest {
    match call {
        OsFunctionCall::Exists(path) => FsRequest::Exists { path },
        OsFunctionCall::IsFile(path) => FsRequest::IsFile { path },
        OsFunctionCall::IsDir(path) => FsRequest::IsDir { path },
        OsFunctionCall::IsSymlink(path) => FsRequest::IsSymlink { path },
        OsFunctionCall::ReadText(path) => FsRequest::ReadText { path },
        OsFunctionCall::ReadBytes(path) => FsRequest::ReadBytes { path },
        OsFunctionCall::WriteText(a) => FsRequest::WriteText {
            path: a.path,
            data: a.data,
        },
        OsFunctionCall::WriteBytes(a) => FsRequest::WriteBytes {
            path: a.path,
            data: a.data,
        },
        OsFunctionCall::AppendText(a) => FsRequest::AppendText {
            path: a.path,
            data: a.data,
        },
        OsFunctionCall::AppendBytes(a) => FsRequest::AppendBytes {
            path: a.path,
            data: a.data,
        },
        OsFunctionCall::WriteBytesAt(a) => FsRequest::WriteBytesAt {
            path: a.path,
            offset: a.offset,
            data: a.data,
        },
        OsFunctionCall::CreateExclusive(a) => FsRequest::CreateExclusive {
            path: a.path,
            mode: a.mode,
            permissions: a.permissions,
        },
        OsFunctionCall::Mkdir(a) => FsRequest::Mkdir {
            path: a.path,
            parents: a.parents,
            exist_ok: a.exist_ok,
        },
        OsFunctionCall::Unlink(path) => FsRequest::Unlink { path },
        OsFunctionCall::Rmdir(path) => FsRequest::Rmdir { path },
        OsFunctionCall::Iterdir(path) => FsRequest::Iterdir { path },
        OsFunctionCall::Stat(path) => FsRequest::Stat { path },
        OsFunctionCall::Rename(a) => FsRequest::Rename { src: a.src, dst: a.dst },
        OsFunctionCall::Resolve(path) => FsRequest::Resolve { path },
        OsFunctionCall::Absolute(path) => FsRequest::Absolute { path },
        OsFunctionCall::Open(a) => FsRequest::Open {
            path: a.path,
            mode: a.mode,
        },
        OsFunctionCall::Getenv(_)
        | OsFunctionCall::GetEnviron
        | OsFunctionCall::DateToday
        | OsFunctionCall::DateTimeNow(_)
        | OsFunctionCall::Urandom(_)
        | OsFunctionCall::Time(_)
        | OsFunctionCall::Sleep(_)
        | OsFunctionCall::SystemSleep(_)
        | OsFunctionCall::AsyncSleep(_)
        | OsFunctionCall::AsyncSystemSleep(_)
        | OsFunctionCall::Import(_)
        | OsFunctionCall::ImportStubs(_)
        | OsFunctionCall::ImportTypeFile(_)
        | OsFunctionCall::GetTypeHints(_) => unreachable!("non-filesystem OS function reached filesystem parser"),
        OsFunctionCall::Scan(_) => unreachable!("scans are run by the mount table, not one mount"),
    }
}

/// Routes a parsed request to the correct backend for the mount mode.
///
/// A scan never arrives here: the mount table runs it over every mount, built
/// from the other requests, which this routes in turn.
pub(super) fn execute(
    request: FsRequest,
    ctx: &mut MountContext<'_>,
    mode: &mut MountMode,
) -> Result<MontyObject, MountError> {
    if request.is_write() && matches!(mode, MountMode::ReadOnly) {
        Err(MountError::ReadOnly(request.primary_path().to_owned()))
    } else {
        match mode {
            MountMode::ReadWrite | MountMode::ReadOnly => direct::execute(request, ctx),
            MountMode::OverlayMemory(state) => overlay::execute(request, ctx, state),
        }
    }
}

/// Answers the four path predicates for a directory scan in one backend
/// lookup, under the same policy each would apply alone.
pub(super) fn path_info(path: &str, ctx: &MountContext<'_>, mode: &MountMode) -> Result<PathInfo, MountError> {
    match mode {
        MountMode::ReadWrite | MountMode::ReadOnly => direct::path_info(path, ctx),
        MountMode::OverlayMemory(state) => overlay::path_info(path, ctx, state, |_| None),
    }
}

/// Lists the directory `path` for a scan with each entry described as
/// [`path_info`] on it would describe it, without a lookup per entry, within
/// what is left of the scan's `budget`.
pub(super) fn scan_list(
    path: &str,
    ctx: &MountContext<'_>,
    mode: &MountMode,
    budget: MemoryBudget,
) -> Result<Vec<(String, EntryInfo)>, MountError> {
    match mode {
        MountMode::ReadWrite | MountMode::ReadOnly => direct::scan_list(path, ctx, budget),
        MountMode::OverlayMemory(state) => overlay::scan_list(path, ctx, state, budget, |_| None),
    }
}

/// Builds the [`MontyFileHandle`] value an `Open` request resolves to.
///
/// The handle carries the **virtual** (sandbox) path — never a host path — so
/// subsequent `read`/`write` calls re-resolve it against the mount descriptor.
pub(super) fn file_handle_result(path: &str, mode: FileMode) -> MontyObject {
    MontyObject::file_handle(MontyFileHandle {
        path: normalize_virtual_path(path).into_owned(),
        mode,
        position: 0,
    })
}
