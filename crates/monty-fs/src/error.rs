//! Error types for filesystem mount operations.

use std::{
    borrow::Cow,
    error::Error,
    fmt,
    io::{self, ErrorKind},
    path::PathBuf,
};

use monty_types::{ExcData, ExcType, MontyException, StringRepr, unicode_decode_error_msg};

/// Errors from mount configuration or filesystem operations.
#[derive(Debug)]
pub enum MountError {
    /// The virtual path does not fall under any configured mount point.
    NoMountPoint(String),

    /// Path traversal or symlink escape detected. The resolved host path is
    /// intentionally NOT included to avoid leaking host filesystem information.
    PathEscape {
        /// The virtual path that the sandbox code attempted to access.
        virtual_path: String,
    },

    /// A path contained an embedded null byte, which no filesystem name may.
    ///
    /// Carries CPython's wording for the operation that saw it rather than a
    /// path: CPython raises this from argument parsing, before the path is
    /// echoed anywhere. See [`OsFunctionCall::embedded_null_message`].
    ///
    /// [`OsFunctionCall::embedded_null_message`]: monty_types::OsFunctionCall::embedded_null_message
    EmbeddedNullByte(&'static str),

    /// A write operation was attempted on a read-only mount.
    ReadOnly(String),

    /// A rename was attempted across different mount points (EXDEV).
    CrossMountRename {
        /// The source virtual path.
        src: String,
        /// The destination virtual path.
        dst: String,
    },

    /// Malformed filesystem operation arguments, reported as `ValueError`.
    InvalidArgument(String),

    /// An I/O error from the host filesystem.
    Io(io::Error, String),

    /// An I/O error from a rename, which CPython reports with both paths
    /// (`'src' -> 'dst'`) whichever end caused it. See [`Self::for_rename`].
    RenameIo {
        /// The underlying error.
        err: io::Error,
        /// The source virtual path.
        src: String,
        /// The destination virtual path.
        dst: String,
    },

    /// A file contained bytes that could not be decoded as UTF-8. Carries the
    /// details needed to reproduce CPython's `UnicodeDecodeError` wording
    /// exactly (see [`monty_types::unicode_decode_error_msg`]).
    InvalidUtf8 {
        /// Byte offset of the first invalid byte.
        start: usize,
        /// End of the invalid byte range (exclusive); `start + 1` for a
        /// single bad byte, further for truncated multi-byte sequences.
        end: usize,
        /// The first invalid byte value, shown in the single-byte message form.
        first_byte: u8,
        /// CPython's reason wording, from [`monty_types::utf8_error_reason`].
        reason: &'static str,
        /// Structured exception fields including the undecodable file bytes
        /// (omitted for files above `UnicodeErrorData::MAX_OBJECT_LEN`), so
        /// hosts can build a real `UnicodeDecodeError`.
        data: ExcData,
    },

    /// Invalid mount configuration (e.g., host path doesn't exist or isn't a directory).
    InvalidMount(String),

    /// Two mounts overlap: their host directories are equal or nested, or they
    /// share a virtual path. Refused at registration: access is checked against
    /// whichever mount the *virtual* path selects, so a file reachable through
    /// two mounts would get the weaker mount's mode — a read-write mount over a
    /// read-only one silently defeats the protection the caller thought they
    /// had configured — and a second mount on one virtual path is unreachable.
    OverlappingMounts {
        /// Virtual path of the mount being added.
        virtual_path: String,
        /// Canonical host path of the mount being added.
        host_path: PathBuf,
        /// Virtual path of the already-registered mount it overlaps.
        existing_virtual_path: String,
        /// Canonical host path of that existing mount.
        existing_host_path: PathBuf,
    },

    /// Cumulative write bytes exceeded the configured per-mount limit.
    /// The configured byte limit that was exceeded.
    WriteLimitExceeded(u64),

    /// An operation would exceed the mount's aggregate memory budget.
    /// The configured byte limit that was exceeded.
    MemoryUsageLimitExceeded(u64),

    /// A directory scan examined more entries than its cap (the payload),
    /// which a glob pattern can multiply far beyond the size of the tree.
    ScanLimitExceeded(u64),
}

impl MountError {
    /// Converts this error into a [`MontyException`] for returning to the sandbox.
    #[must_use]
    pub fn into_exception(self) -> MontyException {
        match self {
            Self::NoMountPoint(path) => MontyException::new(
                ExcType::PermissionError,
                Some(format!("[Errno 13] Permission denied: {}", StringRepr(&path))),
            ),
            Self::PathEscape { virtual_path } => MontyException::new(
                ExcType::PermissionError,
                Some(format!("[Errno 13] Permission denied: {}", StringRepr(&virtual_path))),
            ),
            // A `ValueError`, as in CPython: a null byte is a malformed
            // argument, not a denied path, and answering `PermissionError`
            // implied the sandbox had refused something it could have allowed.
            Self::EmbeddedNullByte(message) => MontyException::new(ExcType::ValueError, Some(message.to_owned())),
            Self::InvalidArgument(message) => MontyException::new(ExcType::ValueError, Some(message)),
            Self::ReadOnly(path) => MontyException::new(
                ExcType::PermissionError,
                Some(format!("[Errno 30] Read-only file system: {}", StringRepr(&path))),
            ),
            Self::CrossMountRename { src, dst } => MontyException::new(
                ExcType::OSError,
                Some(format!(
                    "[Errno 18] Invalid cross-device link: {} -> {}",
                    StringRepr(&src),
                    StringRepr(&dst)
                )),
            ),
            Self::Io(err, path) => io_exception(&err, &StringRepr(&path).to_string()),
            Self::RenameIo { err, src, dst } => {
                io_exception(&err, &format!("{} -> {}", StringRepr(&src), StringRepr(&dst)))
            }
            Self::InvalidUtf8 {
                start,
                end,
                first_byte,
                reason,
                data,
            } => MontyException::new(
                ExcType::UnicodeDecodeError,
                Some(unicode_decode_error_msg("utf-8", first_byte, start, end, reason)),
            )
            .with_data(data),
            Self::InvalidMount(msg) => MontyException::new(ExcType::TypeError, Some(msg)),
            // The caller's intent (e.g. "keep this subdirectory read-only") is
            // reasonable, so the message must state the rule the configuration
            // breaks. This error reaches the host configuring the mounts, never
            // sandboxed code, so naming host paths is fine.
            Self::OverlappingMounts {
                virtual_path,
                host_path,
                existing_virtual_path,
                existing_host_path,
            } => MontyException::new(
                ExcType::ValueError,
                Some(format!(
                    "cannot mount '{}' at '{virtual_path}': it overlaps the mount of '{}' at \
                     '{existing_virtual_path}'; mounts must have distinct virtual paths and disjoint host \
                     directories",
                    host_path.display(),
                    existing_host_path.display(),
                )),
            ),
            Self::WriteLimitExceeded(limit) => MontyException::new(
                ExcType::OSError,
                Some(format!("disk write limit of {} exceeded", format_bytes_pretty(limit))),
            ),
            Self::MemoryUsageLimitExceeded(limit) => MontyException::new(
                ExcType::MemoryError,
                Some(format!(
                    "mount memory usage limit of {} exceeded",
                    format_bytes_pretty(limit)
                )),
            ),
            // Not an `OSError`: glob swallows those, and the caller must learn
            // that the result was cut short rather than see an empty match.
            Self::ScanLimitExceeded(limit) => MontyException::new(
                ExcType::RuntimeError,
                Some(format!("directory scan examined more than {limit} entries")),
            ),
        }
    }

    /// Creates a `MountError::Io` with a constructed `io::Error`.
    pub(super) fn io_err(kind: ErrorKind, msg: &str, vpath: &str) -> Self {
        Self::Io(io::Error::new(kind, msg), vpath.to_owned())
    }

    /// Reports an I/O error from renaming `src` to `dst` with both paths, as
    /// CPython does. Other errors pass through: a sandbox refusal such as
    /// [`Self::PathEscape`] names only the path it refused.
    pub(super) fn for_rename(self, src: &str, dst: &str) -> Self {
        match self {
            Self::Io(err, _) => Self::RenameIo {
                err,
                src: src.to_owned(),
                dst: dst.to_owned(),
            },
            other => other,
        }
    }

    /// Shorthand for a "not found" error.
    pub(super) fn not_found(vpath: &str) -> Self {
        Self::io_err(ErrorKind::NotFound, "No such file or directory", vpath)
    }
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMountPoint(path) => write!(f, "no mount point for path: {path}"),
            Self::PathEscape { virtual_path } => write!(f, "path escape detected: {virtual_path}"),
            Self::EmbeddedNullByte(message) => write!(f, "{message}"),
            Self::ReadOnly(path) => write!(f, "read-only mount: {path}"),
            Self::CrossMountRename { src, dst } => write!(f, "cross-mount rename: {src} -> {dst}"),
            Self::Io(err, path) => write!(f, "I/O error on {path}: {err}"),
            Self::RenameIo { err, src, dst } => write!(f, "I/O error on {src} -> {dst}: {err}"),
            Self::InvalidUtf8 { start, first_byte, .. } => {
                write!(f, "invalid UTF-8 byte 0x{first_byte:02x} at position {start}")
            }
            Self::InvalidArgument(message) => write!(f, "{message}"),
            Self::InvalidMount(msg) => write!(f, "invalid mount: {msg}"),
            Self::OverlappingMounts {
                virtual_path,
                host_path,
                existing_virtual_path,
                existing_host_path,
            } => write!(
                f,
                "overlapping mounts: '{virtual_path}' ('{}') and '{existing_virtual_path}' ('{}')",
                host_path.display(),
                existing_host_path.display()
            ),
            Self::WriteLimitExceeded(limit) => {
                write!(f, "disk write limit of {} exceeded", format_bytes_pretty(*limit))
            }
            Self::MemoryUsageLimitExceeded(limit) => {
                write!(
                    f,
                    "mount memory usage limit of {} exceeded",
                    format_bytes_pretty(*limit)
                )
            }
            Self::ScanLimitExceeded(limit) => write!(f, "directory scan examined more than {limit} entries"),
        }
    }
}

impl Error for MountError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err, _) | Self::RenameIo { err, .. } => Some(err),
            _ => None,
        }
    }
}

/// Converts a host I/O error into the matching `OSError` subclass naming
/// `subject`: one quoted path, or CPython's `'src' -> 'dst'` pair.
///
/// Uses hardcoded POSIX errno values rather than `raw_os_error()` so sandboxed
/// code sees the same codes on every host: Windows uses different native codes
/// (e.g. 3 for ERROR_PATH_NOT_FOUND vs POSIX 2 for ENOENT).
fn io_exception(err: &io::Error, subject: &str) -> MontyException {
    let (exc_type, reason): (ExcType, Cow<'_, str>) = match err.kind() {
        ErrorKind::NotFound => (ExcType::FileNotFoundError, "[Errno 2] No such file or directory".into()),
        ErrorKind::AlreadyExists => (ExcType::FileExistsError, "[Errno 17] File exists".into()),
        ErrorKind::PermissionDenied => (ExcType::PermissionError, "[Errno 13] Permission denied".into()),
        ErrorKind::IsADirectory => (ExcType::IsADirectoryError, "[Errno 21] Is a directory".into()),
        ErrorKind::NotADirectory => (ExcType::NotADirectoryError, "[Errno 20] Not a directory".into()),
        ErrorKind::DirectoryNotEmpty => (ExcType::OSError, "[Errno 39] Directory not empty".into()),
        ErrorKind::InvalidFilename => (ExcType::OSError, "[Errno 36] File name too long".into()),
        _ => (ExcType::OSError, err.to_string().into()),
    };
    MontyException::new(exc_type, Some(format!("{reason}: {subject}")))
}

/// Formats a byte count as a human-readable string using decimal SI units.
///
/// Uses KB (1,000), MB (1,000,000), GB (1,000,000,000) to match common disk
/// size conventions. Values below 1 KB are displayed as whole bytes. Larger
/// values use one decimal place (e.g. `"1.5 MB"`), dropping the decimal when
/// it would be `.0`.
fn format_bytes_pretty(bytes: u64) -> String {
    const KB: u64 = 1_000;
    const MB: u64 = 1_000_000;
    const GB: u64 = 1_000_000_000;
    const TB: u64 = 1_000_000_000_000;

    if bytes < KB {
        return format!("{bytes} bytes");
    }

    let (value, unit) = if bytes < MB {
        (bytes as f64 / KB as f64, "KB")
    } else if bytes < GB {
        (bytes as f64 / MB as f64, "MB")
    } else if bytes < TB {
        (bytes as f64 / GB as f64, "GB")
    } else {
        (bytes as f64 / TB as f64, "TB")
    };

    // Drop the decimal place when it rounds to `.0` for cleaner display.
    let tenths = (value * 10.0).round() % 10.0;
    if tenths < f64::EPSILON {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}
