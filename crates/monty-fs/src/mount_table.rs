//! Mount table for mapping virtual paths to host directories.
//!
//! The [`MountTable`] manages a collection of mount points, each mapping a
//! virtual path to a real host directory with a specific access mode.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[cfg(unix)]
use cap_std::fs::MetadataExt;
use cap_std::{ambient_authority, fs::Dir};
use monty_types::{ModuleRead, MontyObject, MontyPath, OsFunctionCall, normalize_virtual_path};

use super::{
    common::{Deadline, MountContext},
    dispatch,
    error::MountError,
    mount_mode::MountMode,
    path_security::{contains_null_byte, reject_overlong_path},
    scan,
};

/// Default aggregate memory budget for one mount, in bytes; the only place
/// the value is stated, so docs and bindings refer to it by name.
pub const DEFAULT_MEMORY_USAGE_LIMIT: u64 = 50_000_000;

/// Outcome of [`MountTable::handle_os_call`].
///
/// The call is consumed so write payloads can be moved into overlay storage;
/// when no mount covers it, ownership is handed back so the caller can
/// surface the call to its fallback handler (host callback, `on_no_handler`).
#[derive(Debug)]
pub enum MountCallOutcome {
    /// A mount covered the call and serviced it (successfully or not).
    Handled(Result<MontyObject, MountError>),
    /// Non-filesystem op or no matching mount — the call, returned unchanged.
    NotHandled(OsFunctionCall),
}

/// A collection of mount points mapping virtual paths to host directories.
///
/// Mounts are checked in longest-prefix-first order so that more specific
/// mounts take precedence.
#[derive(Debug, Default)]
pub struct MountTable {
    /// Sorted by `virtual_path` length descending (longest first).
    mounts: Vec<Mount>,
}

impl MountTable {
    /// Creates a new empty mount table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a mount point mapping a virtual path to a host directory.
    ///
    /// The host directory is opened once here, and every later operation runs
    /// relative to that descriptor — so the mount stays attached to the
    /// directory that was named, whatever the host does to the path afterwards.
    /// Mount memory uses [`DEFAULT_MEMORY_USAGE_LIMIT`] unless a pre-built
    /// [`Mount`] overrides it.
    ///
    /// With [`MountMode::ReadWrite`], files written by sandboxed code persist
    /// on the host. Read that variant's warning before choosing it.
    ///
    /// # Errors
    ///
    /// Returns [`MountError::InvalidMount`] if the virtual path is not absolute,
    /// the host path doesn't exist or isn't a directory, or it cannot be opened
    /// — on macOS/BSD that includes a search-only (`0o111`) directory, which
    /// Linux accepts because it opens directories with `O_PATH`.
    /// Returns [`MountError::OverlappingMounts`] if the mount overlaps an
    /// already-registered one (see [`Self::push_mount`]).
    pub fn mount(
        &mut self,
        virtual_path: &str,
        host_path: impl AsRef<Path>,
        mode: MountMode,
        write_bytes_limit: Option<u64>,
    ) -> Result<(), MountError> {
        self.push_mount(Mount::new(virtual_path, host_path, mode, write_bytes_limit)?)
    }

    /// Adds a pre-built [`Mount`] to the table.
    ///
    /// Use this when a mount was validated before the table was assembled.
    ///
    /// # Errors
    ///
    /// Returns [`MountError::OverlappingMounts`] if the mount's host directory
    /// is an existing mount's, contains it or lies inside it, or if its virtual
    /// path is already mounted. Access mode is checked only against the mount
    /// the *virtual* path selects, so a host file reachable through two mounts
    /// would take the weaker mode — e.g. a read-write mount of a directory
    /// silently defeats a read-only mount of its subdirectory — and a second
    /// mount on the same virtual path would never be reached at all. Mounting
    /// disjoint host directories at nested virtual paths (`/data`, `/data/sub`)
    /// remains fine: the longest-prefix rule routes each path to exactly one
    /// mount.
    pub fn push_mount(&mut self, mount: Mount) -> Result<(), MountError> {
        // Canonical host paths cannot see two routes to the same file through a
        // hard link or bind mount, but the sandbox can create neither — that
        // would need pre-existing host state, i.e. a hostile *host*, which
        // mount configuration already trusts.
        if let Some(existing) = self.mounts.iter().find(|existing| mounts_overlap(existing, &mount)) {
            return Err(MountError::OverlappingMounts {
                virtual_path: mount.virtual_path().to_owned(),
                host_path: mount.host_path().to_owned(),
                existing_virtual_path: existing.virtual_path().to_owned(),
                existing_host_path: existing.host_path().to_owned(),
            });
        }
        // Keep mounts sorted longest-prefix-first so dispatch can stop at the
        // first match without re-sorting the whole table on every insertion.
        let insert_at = self
            .mounts
            .partition_point(|existing| existing.virtual_path().len() > mount.virtual_path().len());
        self.mounts.insert(insert_at, mount);
        Ok(())
    }

    /// Handles an OS call using the mount table.
    ///
    /// Consumes the call so a covered write's payload is *moved* into the
    /// backend (overlay storage retains it without a copy). Routing happens
    /// on a borrow first, so [`MountCallOutcome::NotHandled`] hands the call
    /// back untouched for the caller's fallback handler (a host callback or
    /// [`OsFunctionCall::on_no_handler`]).
    ///
    /// Path length and null bytes are checked before anything else touches the
    /// path, so both apply whether or not a mount covers it — as in CPython,
    /// where neither reaches a syscall.
    pub fn handle_os_call(&mut self, call: OsFunctionCall) -> MountCallOutcome {
        self.handle_os_call_within(call, None)
    }

    /// [`Self::handle_os_call`] under a time limit: a covered call that outlasts
    /// `limit` fails with [`MountError::TimeLimitExceeded`], which the sandbox
    /// sees as `TimeoutError`. `None` is unlimited.
    ///
    /// The limit is cooperative: work whose length sandbox code controls polls
    /// it, a stalled syscall does not. A zero limit refuses every covered call.
    pub fn handle_os_call_within(&mut self, call: OsFunctionCall, limit: Option<Duration>) -> MountCallOutcome {
        let deadline = Deadline::after(limit);
        if let Some(primary_path) = call.fs_primary_path() {
            // Length first: it is the only check that stays O(1) on a hostile
            // path, so a null scan must not run ahead of it. A path that is
            // both reports its length, where CPython reports the null byte.
            let rejection = reject_overlong_path(primary_path).err().or_else(|| {
                contains_null_byte(primary_path)
                    .then(|| MountError::EmbeddedNullByte(call.embedded_null_message(false)))
            });
            if let Some(e) = rejection {
                // Both make CPython's predicates answer `False` rather than
                // raise — `pathlib` swallows `OSError` and `ValueError` alike.
                MountCallOutcome::Handled(if call.is_existence_check() {
                    Ok(MontyObject::bool(false))
                } else {
                    Err(e)
                })
            } else {
                match self.route_call(primary_path, &call) {
                    Some(Ok(index)) => MountCallOutcome::Handled(
                        deadline.check().and_then(|()| self.execute_on(index, call, deadline)),
                    ),
                    Some(Err(err)) => MountCallOutcome::Handled(Err(err)),
                    None => MountCallOutcome::NotHandled(call),
                }
            }
        } else {
            MountCallOutcome::NotHandled(call)
        }
    }

    /// Reads one candidate file of an `import` the host answers itself, as
    /// `Path.read_text` would: [`ModuleRead::NotHandled`] when no mount covers
    /// `path`. Hosts pass it to [`find_module_file`](monty_types::find_module_file).
    pub fn read_module(&mut self, path: &str) -> ModuleRead {
        self.read_module_within(path, None)
    }

    /// [`Self::read_module`] under a time limit, as [`Self::handle_os_call_within`].
    pub fn read_module_within(&mut self, path: &str, limit: Option<Duration>) -> ModuleRead {
        let call = OsFunctionCall::ReadText(MontyPath::new(path.to_owned()));
        match self.handle_os_call_within(call, limit) {
            MountCallOutcome::Handled(Ok(text)) => ModuleRead::from_result(text.into()),
            MountCallOutcome::Handled(Err(err)) => ModuleRead::from_exception(err.into_exception()),
            MountCallOutcome::NotHandled(_) => ModuleRead::NotHandled,
        }
    }

    /// Returns `true` if no mount points are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }

    /// Returns the number of configured mount points.
    #[must_use]
    pub fn len(&self) -> usize {
        self.mounts.len()
    }

    /// Selects the mount that should handle `call`, routing on borrowed paths
    /// so the call itself stays intact for [`MountCallOutcome::NotHandled`].
    ///
    /// Rename requests require both source and destination to resolve to the
    /// same longest-prefix mount. Other requests only route on the primary path.
    ///
    /// One side covered and the other not is refused rather than handed on: the
    /// fallback answers on raw virtual paths, skipping the mount's access mode.
    fn route_call(&self, primary_path: &str, call: &OsFunctionCall) -> Option<Result<usize, MountError>> {
        let src_mount_index = self.find_mount_index(primary_path);

        if let Some(dst_path) = call.rename_destination() {
            // The destination gets the same pre-routing checks the source had
            // above, so an unusable name is refused even when neither side is
            // mounted. `in dst` is what tells the two apart to the caller.
            if let Err(e) = reject_overlong_path(dst_path) {
                return Some(Err(e));
            }
            if contains_null_byte(dst_path) {
                return Some(Err(MountError::EmbeddedNullByte(call.embedded_null_message(true))));
            }
            match (src_mount_index, self.find_mount_index(dst_path)) {
                // Neither side is ours; the whole call belongs to the fallback.
                (None, None) => None,
                (Some(src), Some(dst)) if src == dst => Some(Ok(src)),
                _ => Some(Err(MountError::CrossMountRename {
                    src: primary_path.to_owned(),
                    dst: dst_path.to_owned(),
                })),
            }
        } else {
            src_mount_index.map(Ok)
        }
    }

    /// Runs `call` on the mount at `index`. A scan reads through the whole
    /// table, since a descendant of its root may lie in a mount nested below it.
    fn execute_on(
        &mut self,
        index: usize,
        call: OsFunctionCall,
        deadline: Deadline,
    ) -> Result<MontyObject, MountError> {
        match call {
            OsFunctionCall::Scan(args) => scan::execute(&args, &mut self.mounts, index, deadline),
            call => self.mounts[index].execute(call, deadline),
        }
    }

    /// Finds the longest-prefix mount index for `virtual_path`.
    fn find_mount_index(&self, virtual_path: &str) -> Option<usize> {
        find_mount(&self.mounts, virtual_path)
    }
}

/// Finds the index of the longest-prefix mount for `virtual_path` in `mounts`,
/// which [`MountTable`] keeps sorted longest prefix first.
pub(super) fn find_mount(mounts: &[Mount], virtual_path: &str) -> Option<usize> {
    let normalized = normalize_virtual_path(virtual_path);
    mounts
        .iter()
        .position(|mount| path_matches_mount(&normalized, mount.virtual_path()))
}

/// A single mount point mapping a virtual path to a host directory.
///
/// Owns the [`MountMode`] which includes overlay state for
/// [`MountMode::OverlayMemory`] mounts. It can be constructed before its table
/// and transferred into it with [`MountTable::push_mount`].
#[derive(Debug)]
pub struct Mount {
    /// The opened directory this mount serves, and the virtual path it answers on.
    root: MountRoot,
    /// Access mode (also owns overlay state for [`MountMode::OverlayMemory`]).
    mode: MountMode,
    /// Cumulative bytes written through this mount (monotonically increasing).
    write_bytes_used: u64,
    /// Optional cap on cumulative bytes written. When exceeded, writes raise `OSError`.
    write_bytes_limit: Option<u64>,
    /// Aggregate budget for retained overlay data and transient results.
    memory_usage_limit: u64,
}

impl Mount {
    /// Creates a new mount point, opening a descriptor on the host directory.
    /// Mount memory defaults to [`DEFAULT_MEMORY_USAGE_LIMIT`].
    ///
    /// A host mounting the same directory repeatedly should open a [`MountRoot`]
    /// once and use [`Mount::with_root`], resolving the name only once.
    ///
    /// # Errors
    ///
    /// Returns [`MountError::InvalidMount`] if the virtual path is not absolute,
    /// or the host path cannot be opened as a directory or canonicalized.
    pub fn new(
        virtual_path: &str,
        host_path: impl AsRef<Path>,
        mode: MountMode,
        write_bytes_limit: Option<u64>,
    ) -> Result<Self, MountError> {
        Ok(Self::with_root(
            MountRoot::open(virtual_path, host_path)?,
            mode,
            write_bytes_limit,
        ))
    }

    /// Mounts an already-opened [`MountRoot`], touching no filesystem at all.
    /// Mount memory defaults to [`DEFAULT_MEMORY_USAGE_LIMIT`].
    #[must_use]
    pub fn with_root(root: MountRoot, mode: MountMode, write_bytes_limit: Option<u64>) -> Self {
        Self {
            root,
            mode,
            write_bytes_used: 0,
            write_bytes_limit,
            memory_usage_limit: DEFAULT_MEMORY_USAGE_LIMIT,
        }
    }

    /// Returns the opened root, to clone into a later mount of the same directory.
    #[must_use]
    pub fn root(&self) -> &MountRoot {
        &self.root
    }

    /// Returns the normalized virtual path prefix for this mount.
    #[must_use]
    pub fn virtual_path(&self) -> &str {
        self.root.virtual_path()
    }

    /// Returns the canonical host directory path. Used for diagnostics and the
    /// overlap check in [`MountTable::push_mount`]; operations never resolve
    /// through it.
    #[must_use]
    pub fn host_path(&self) -> &Path {
        self.root.host_path()
    }

    /// Returns the access mode for this mount.
    #[must_use]
    pub fn mode(&self) -> &MountMode {
        &self.mode
    }

    /// Returns the optional write bytes limit for this mount.
    #[must_use]
    pub fn write_bytes_limit(&self) -> Option<u64> {
        self.write_bytes_limit
    }

    /// Returns the aggregate mount memory budget.
    #[must_use]
    pub fn memory_usage_limit(&self) -> u64 {
        self.memory_usage_limit
    }

    /// Overrides the aggregate mount memory budget.
    #[must_use]
    pub fn with_memory_usage_limit(mut self, limit: u64) -> Self {
        self.memory_usage_limit = limit;
        self
    }

    /// Returns memory currently retained by this mount's overlay.
    #[must_use]
    pub fn memory_usage(&self) -> u64 {
        match &self.mode {
            MountMode::OverlayMemory(state) => state.memory_usage(),
            MountMode::ReadWrite | MountMode::ReadOnly => 0,
        }
    }

    /// Returns the cumulative number of bytes written through this mount.
    #[must_use]
    pub fn write_bytes_used(&self) -> u64 {
        self.write_bytes_used
    }

    /// Executes a filesystem call against this mount, consuming it so write
    /// payloads move into the backend.
    fn execute(&mut self, call: OsFunctionCall, deadline: Deadline) -> Result<MontyObject, MountError> {
        if let OsFunctionCall::CreateExclusive(args) = &call {
            args.validate()
                .map_err(|message| MountError::InvalidArgument(message.to_owned()))?;
        }
        if let OsFunctionCall::WriteBytesAt(args) = &call {
            args.validate()
                .map_err(|message| MountError::InvalidArgument(message.to_owned()))?;
        }
        let (mut ctx, mode) = self.backend(deadline);
        dispatch::execute(dispatch::fs_request_from_call(call), &mut ctx, mode)
    }

    /// The context and mode a request on this mount runs against.
    pub(super) fn backend(&mut self, deadline: Deadline) -> (MountContext<'_>, &mut MountMode) {
        let ctx = MountContext {
            mount_virtual: &self.root.virtual_path,
            mount_dir: &self.root.dir,
            write_bytes_used: &mut self.write_bytes_used,
            write_bytes_limit: self.write_bytes_limit,
            memory_usage_limit: self.memory_usage_limit,
            deadline,
        };
        (ctx, &mut self.mode)
    }
}

/// A host directory opened once, mountable as often as the host likes — though
/// at most once per table, see [`MountTable::push_mount`]; cloning shares the
/// descriptor.
///
/// Reuse one instead of re-deriving a mount from its path: sandbox code that
/// can rename inside a parent mount redirects that name between rebuilds, and
/// an open descriptor cannot be redirected.
#[derive(Debug, Clone)]
pub struct MountRoot {
    /// Virtual path prefix (absolute, normalized).
    virtual_path: String,
    /// Canonical host directory path. Diagnostics and the overlap check only —
    /// operations resolve through `dir`, never this path.
    host_path: PathBuf,
    /// Identity of the opened directory, so the overlap check recognises the
    /// same directory under two labels; see [`dir_identity`].
    identity: Option<DirIdentity>,
    /// Descriptor for the mounted directory — the sandbox boundary, which
    /// resolution cannot leave. Shared, so every mount built from this root is
    /// the same directory rather than the same name resolved again.
    dir: Arc<Dir>,
}

impl MountRoot {
    /// Opens `host_path`, pinning the root to the directory that is there now.
    ///
    /// # Errors
    ///
    /// Returns [`MountError::InvalidMount`] if the virtual path is not absolute,
    /// or the host path cannot be opened as a directory or canonicalized.
    pub fn open(virtual_path: &str, host_path: impl AsRef<Path>) -> Result<Self, MountError> {
        let host_path = host_path.as_ref();

        if !virtual_path.starts_with('/') {
            return Err(MountError::InvalidMount(format!(
                "virtual path must be absolute, got: '{virtual_path}'"
            )));
        }

        let normalized_virtual = normalize_virtual_path(virtual_path);

        // The only use of ambient authority, and the mount's whole trust root.
        // Deliberately first: resolving the name to a validated path and *then*
        // opening that path would let whoever can rename in the parent swap a
        // symlink into the gap. The directory check rides on the open itself
        // (`O_DIRECTORY`, a handle `metadata()` on Windows), so it cannot.
        let dir = Dir::open_ambient_dir(host_path, ambient_authority())
            .map_err(|e| MountError::InvalidMount(format!("cannot open host path '{}': {e}", host_path.display())))?;

        // Nothing resolves through this path — it labels the descriptor for
        // diagnostics and keys the overlap check in `MountTable::push_mount`.
        // Resolved after the open, so a host racing it leaves a stale label on
        // the right descriptor, never the reverse. Still fatal on failure:
        // callers copy this out as a mount's durable identity, and a relative
        // path would later re-resolve against the process CWD.
        let canonical_host = fs::canonicalize(host_path).map_err(|e| {
            MountError::InvalidMount(format!("cannot resolve host path '{}': {e}", host_path.display()))
        })?;
        let identity = dir_identity(&dir)
            .map_err(|e| MountError::InvalidMount(format!("cannot stat host path '{}': {e}", host_path.display())))?;

        Ok(Self {
            virtual_path: normalized_virtual.into_owned(),
            host_path: canonical_host,
            identity,
            dir: Arc::new(dir),
        })
    }

    /// Returns the normalized virtual path prefix this root answers on.
    #[must_use]
    pub fn virtual_path(&self) -> &str {
        &self.virtual_path
    }

    /// Returns the canonical host directory path. Diagnostics and the overlap
    /// check only — operations never resolve through it.
    #[must_use]
    pub fn host_path(&self) -> &Path {
        &self.host_path
    }
}

/// Device and inode of an opened directory: the identity that survives a rename.
type DirIdentity = (u64, u64);

/// Reads the opened directory's identity from its descriptor, or `None` where
/// the label needs no backing: on Windows the open handle blocks renames, so a
/// root's canonical path stays true for as long as the root exists, whereas
/// on Unix the directory can be renamed under its label between two opens.
#[cfg(unix)]
fn dir_identity(dir: &Dir) -> io::Result<Option<DirIdentity>> {
    let metadata = dir.dir_metadata()?;
    Ok(Some((metadata.dev(), metadata.ino())))
}

/// See the Unix variant.
#[cfg(not(unix))]
fn dir_identity(_dir: &Dir) -> io::Result<Option<DirIdentity>> {
    Ok(None)
}

/// Whether two mounts collide: the same opened directory (by identity, so a
/// rename between opens cannot hide it), host paths that nest or coincide, or
/// the same virtual path. Host nesting is checked component-wise on canonical
/// labels, so `/a/bc` does not overlap `/a/b`; a handle cannot express
/// ancestry, so that part stays lexical.
fn mounts_overlap(a: &Mount, b: &Mount) -> bool {
    let same_dir = a.root().identity.is_some() && a.root().identity == b.root().identity;
    same_dir
        || a.host_path().starts_with(b.host_path())
        || b.host_path().starts_with(a.host_path())
        || a.virtual_path() == b.virtual_path()
}

/// Checks whether `normalized_path` falls under `mount_virtual_path`.
fn path_matches_mount(normalized_path: &str, mount_virtual_path: &str) -> bool {
    if mount_virtual_path == "/" || normalized_path == mount_virtual_path {
        true
    } else {
        normalized_path.starts_with(mount_virtual_path)
            && normalized_path.as_bytes().get(mount_virtual_path.len()) == Some(&b'/')
    }
}
