//! Implementation of the `os` module.
//!
//! Environment access (`getenv`, `environ`), filesystem wrappers (`listdir`,
//! `stat`, `mkdir`, `makedirs`, `remove`, `unlink`, `rmdir`, `rename`,
//! `replace`), the pure `fspath`, the `os.path` submodule (see `os_path`)
//! and the POSIX path constants (`sep`, `linesep`, `name`, ...). The sandbox
//! always presents a POSIX view regardless of host OS, so the constants are
//! fixed.
//!
//! Filesystem functions never touch the host directly: they yield an
//! [`OsFunctionCall`] (the same variants `pathlib.Path` methods use) for the
//! host to permit or reject. `os.listdir` reuses the `Iterdir` call and
//! reduces the returned child paths to bare names via
//! [`PreConversionEffect::ListdirNames`] (see `os_dispatch::listdir_names`).
//!
//! `dir_fd` / `follow_symlinks` keyword arguments are parsed for signature
//! parity but rejected with the `NotImplementedError` CPython raises on
//! platforms without them — Monty never supports fd-relative paths. An int
//! where CPython accepts an fd as the path is a closed fd here, so it fails
//! as one would there (see [`PathArgError`]).

use monty_types::{GetenvArgs, MkdirCallArgs, MontyObject, MontyPath, OsFunctionCall, RenameCallArgs, UrandomArgs};
use num_traits::Signed;

use crate::{
    args::{ArgValues, FromArgs, LaxBool},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    intern::{StaticStrings, StringId},
    modules::ModuleFunctions,
    object_bridge::MontyObjectExt,
    os_dispatch::{PreConversionEffect, value_to_owned_string},
    types::{
        Bytes, Module, Property, PyTrait, Type, TypeRef,
        dir_scan::{scandir_call, walk_call},
        property::ZeroArgOsProperty,
    },
    value::Value,
    virtual_path::posix_join,
};

/// OS module functions.
#[monty_macros::explicit_discriminants(checksum = 0x0d2e_78c4_45c1_f709)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum OsFunctions {
    Getenv = 0,
    Listdir = 1,
    Stat = 2,
    Mkdir = 3,
    Makedirs = 4,
    Remove = 5,
    Unlink = 6,
    Rmdir = 7,
    Rename = 8,
    Replace = 9,
    Fspath = 10,
    Getcwd = 11,
    Getcwdb = 12,
    Chdir = 13,
    Urandom = 14,
    Scandir = 15,
    Walk = 16,
}

/// Creates the `os` module.
///
/// Functions yield to the host via `OsFunction` callbacks (except the pure
/// `fspath`); constants are fixed POSIX values since the sandbox path model
/// is always POSIX.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    /// Shorthand for the function-attribute entries in the table below.
    fn function(f: OsFunctions) -> Value {
        Value::ModuleFunction(ModuleFunctions::Os(f))
    }

    let attrs = [
        // Callables — each dispatches through `ModuleFunctions::Os`.
        (StaticStrings::Getenv, function(OsFunctions::Getenv)),
        (StaticStrings::Listdir, function(OsFunctions::Listdir)),
        (StaticStrings::StatMethod, function(OsFunctions::Stat)),
        (StaticStrings::Mkdir, function(OsFunctions::Mkdir)),
        (StaticStrings::Makedirs, function(OsFunctions::Makedirs)),
        (StaticStrings::Remove, function(OsFunctions::Remove)),
        (StaticStrings::Unlink, function(OsFunctions::Unlink)),
        (StaticStrings::Rmdir, function(OsFunctions::Rmdir)),
        (StaticStrings::Rename, function(OsFunctions::Rename)),
        (StaticStrings::Replace, function(OsFunctions::Replace)),
        (StaticStrings::Getcwd, function(OsFunctions::Getcwd)),
        (StaticStrings::Getcwdb, function(OsFunctions::Getcwdb)),
        (StaticStrings::Chdir, function(OsFunctions::Chdir)),
        (StaticStrings::Urandom, function(OsFunctions::Urandom)),
        (StaticStrings::Scandir, function(OsFunctions::Scandir)),
        (StaticStrings::Walk, function(OsFunctions::Walk)),
        (StaticStrings::OsFspath, function(OsFunctions::Fspath)),
        // os.environ — property that yields the host environment as a dict.
        (
            StaticStrings::Environ,
            Value::Property(Property::Os(ZeroArgOsProperty::GetEnviron)),
        ),
        (
            StaticStrings::Path,
            Value::Ref(vm.import_native(StaticStrings::Posixpath).expect("posixpath is native")),
        ),
        // POSIX path constants — the sandbox path model is POSIX on every host.
        (StaticStrings::Sep, Value::InternString(StringId::from_ascii(b'/'))),
        (StaticStrings::Pathsep, Value::InternString(StringId::from_ascii(b':'))),
        (
            StaticStrings::Defpath,
            Value::InternString(vm.interns.intern_static(StaticStrings::DefpathString)),
        ),
        (StaticStrings::Altsep, Value::None),
        (StaticStrings::Extsep, Value::InternString(StringId::from_ascii(b'.'))),
        (StaticStrings::Curdir, Value::InternString(StringId::from_ascii(b'.'))),
        (
            StaticStrings::Pardir,
            Value::InternString(vm.interns.intern_static(StaticStrings::ParentDirString)),
        ),
        (StaticStrings::Linesep, Value::InternString(StringId::from_ascii(b'\n'))),
        (
            StaticStrings::Name,
            Value::InternString(vm.interns.intern_static(StaticStrings::Posix)),
        ),
        (
            StaticStrings::Devnull,
            Value::InternString(vm.interns.intern_static(StaticStrings::DevNullString)),
        ),
    ];

    let mut module = Module::new(StaticStrings::Os, vm.interns);
    for (attr, value) in attrs {
        module.set_attr(attr, value, vm);
    }
    module
}

/// Dispatches a call to an os module function.
///
/// Returns `CallResult::OsCall` for functions that need host involvement,
/// or `CallResult::Value` for functions that can be computed immediately.
pub(super) fn call(vm: &mut VM<'_>, functions: OsFunctions, args: ArgValues) -> RunResult<CallResult> {
    match functions {
        OsFunctions::Getenv => getenv(vm, args),
        OsFunctions::Listdir => listdir(vm, args),
        OsFunctions::Stat => stat(vm, args),
        OsFunctions::Mkdir => mkdir(vm, args),
        OsFunctions::Makedirs => makedirs(vm, args),
        OsFunctions::Remove => remove(vm, args),
        OsFunctions::Unlink => unlink(vm, args),
        OsFunctions::Rmdir => rmdir(vm, args),
        OsFunctions::Rename => rename(vm, args),
        OsFunctions::Replace => replace(vm, args),
        OsFunctions::Fspath => fspath(vm, args),
        OsFunctions::Getcwd => getcwd(vm, args),
        OsFunctions::Getcwdb => getcwdb(vm, args),
        OsFunctions::Chdir => chdir(vm, args),
        OsFunctions::Urandom => urandom(vm, args),
        OsFunctions::Scandir => scandir(vm, args),
        OsFunctions::Walk => walk(vm, args),
    }
}

/// `os.scandir(path=None)` argument shape — clinic-parsed with the
/// `at_most_total` pre-count, like `os.listdir`.
#[derive(FromArgs)]
#[from_args(name = "scandir", at_most_total)]
struct ScandirArgs {
    #[from_args(default = Value::None)]
    path: Value,
}

/// Implementation of `os.scandir(path=None)`: one depth-one host scan,
/// answered with a `ScandirIterator` whose entries need no further host calls.
fn scandir(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ScandirArgs { path } = ScandirArgs::from_args(args, vm)?;
    defer_drop!(path, vm);
    let path = if matches!(path, Value::None) {
        MontyPath::from(".")
    } else {
        extract_os_path(path, "scandir", "path", PathAccepts::FdOrNone, vm)?
    };
    // An empty path fails with ENOENT at the VM's OS-call exit, as in CPython.
    Ok(scandir_call(path))
}

/// `os.walk(top, topdown=True, onerror=None, followlinks=False)` argument
/// shape — a pure-Python generator in CPython, hence `style = def`.
#[derive(FromArgs)]
#[from_args(name = "walk", style = def)]
struct WalkArgs {
    top: Value,
    #[from_args(default = LaxBool::new(true))]
    topdown: LaxBool,
    #[from_args(default = Value::None)]
    onerror: Value,
    #[from_args(default = LaxBool::new(false))]
    followlinks: LaxBool,
}

/// Implementation of `os.walk(top, topdown=True, onerror=None, followlinks=False)`.
///
/// One host scan reads the whole tree; the returned iterator then walks it,
/// honouring `dirnames` pruning and calling `onerror` as CPython's generator
/// does. `top` is converted eagerly, so a bad type raises here rather than at
/// the first `next()`.
fn walk(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let WalkArgs {
        top,
        topdown,
        onerror,
        followlinks,
    } = WalkArgs::from_args(args, vm)?;
    defer_drop!(top, vm);
    let top = match extract_path(top, vm, ExcType::type_error_fspath) {
        Ok(top) => top,
        Err(err) => {
            onerror.drop_with(vm);
            return Err(err);
        }
    };
    walk_call(
        top.into_string(),
        false,
        topdown.bool(),
        onerror,
        followlinks.bool(),
        vm,
    )
}

/// `os.urandom(size, /)` argument shape: clinic-parsed, positional-only.
#[derive(FromArgs)]
#[from_args(name = "urandom")]
struct UrandomFnArgs {
    #[from_args(pos_only)]
    size: Value,
}

/// Implementation of `os.urandom(size)`: asks the host for `size` bytes of
/// entropy. `size` is checked here so a negative count never reaches a
/// handler, and checked against the memory limit before the call so an
/// oversized request never leaves the sandbox when a limit is set (hosts
/// still cap it themselves). The reply must be exactly `size` bytes,
/// enforced by [`PreConversionEffect::UrandomLength`] before it is converted.
fn urandom(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let UrandomFnArgs { size } = UrandomFnArgs::from_args(args, vm)?;
    defer_drop!(size, vm);
    let size = size.as_int_with_overflow(vm, ExcType::overflow_c_ssize_t)?;
    if size < 0 {
        return Err(ExcType::value_error("size cannot be negative"));
    }
    // `ssize_t` is the platform's word, so a 32-bit target rejects here as CPython does.
    let len = usize::try_from(size).map_err(|_| ExcType::overflow_c_ssize_t())?;
    vm.heap.tracker().check_allocation(len)?;
    Ok(CallResult::OsCallWithEffect {
        call: OsFunctionCall::Urandom(UrandomArgs { size: len as u64 }),
        effect: PreConversionEffect::UrandomLength { size: len }.into(),
    })
}

/// Implementation of `os.getcwd()` — the sandbox's virtual working
/// directory, held by the VM so no host round-trip is needed.
fn getcwd(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    args.check_zero_args("getcwd", vm.heap)?;
    Ok(CallResult::Value(Value::from_str(vm.cwd.as_ref(), vm.heap)))
}

/// Implementation of `os.getcwdb()`: the working directory as bytes.
///
/// Virtual paths are always UTF-8, so this is `os.getcwd().encode()` with no
/// filesystem encoding involved.
fn getcwdb(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    args.check_zero_args("getcwdb", vm.heap)?;
    Ok(CallResult::Value(Bytes::allocate(vm.cwd.as_bytes().to_vec(), vm.heap)))
}

/// `os.chdir(path)` accepts a positional or keyword path, with CPython's total-count check.
#[derive(FromArgs)]
#[from_args(name = "chdir", style = c_named, at_most_total)]
struct ChdirArgs {
    path: Value,
}

/// Implementation of `os.chdir(path)`.
///
/// The VM owns the working directory, but the target must exist and be a
/// directory, so the resolved path goes to the host as a `Path.stat` call
/// with a [`PreConversionEffect::Chdir`] that adopts it on a directory reply.
/// `FileNotFoundError` therefore comes from the host, `NotADirectoryError`
/// from the resume side.
fn chdir(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ChdirArgs { path } = ChdirArgs::from_args(args, vm)?;
    defer_drop!(path, vm);
    let spelled = extract_os_path(path, "chdir", "path", PathAccepts::Fd, vm)?;
    if spelled.is_empty() {
        // CPython's `chdir("")` fails with ENOENT; the host would otherwise stat the root.
        return Err(ExcType::file_not_found_error(""));
    }
    if spelled.contains('\0') {
        // The VM's generic NUL check names the `Path.stat` call this becomes; CPython names `chdir`.
        return Err(ExcType::value_error("chdir: embedded null character in path"));
    }
    // Keep every component until the host validates the target; normalize on success.
    let path = posix_join(vm.cwd, &spelled);
    Ok(CallResult::OsCallWithEffect {
        call: OsFunctionCall::Stat(MontyPath::new(path.clone())),
        effect: PreConversionEffect::Chdir {
            path,
            spelled: spelled.into_string(),
        }
        .into(),
    })
}

/// `os.getenv(key, default=None)` argument shape. CPython implements
/// `os.getenv` as a Python `def`, so `style = def` binds `key` and `default`
/// by keyword as well as by position.
#[derive(FromArgs)]
#[from_args(name = "getenv", style = def)]
struct GetenvCallArgs {
    key: Value,
    #[from_args(default = Value::None)]
    default: Value,
}

/// Implementation of `os.getenv(key, default=None)`.
///
/// The `key`-must-be-`str` check is done by hand rather than by a `FromArgs` converter so the
/// error matches CPython's wording exactly — CPython routes `os.getenv`
/// through `os.environ.__getitem__`, whose `check_str` helper raises
/// `TypeError("str expected, not <type>")`. That wording is bespoke to
/// `os._Environ` in the CPython stdlib, so it lives inline here rather
/// than as a shared helper.
fn getenv(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let GetenvCallArgs {
        key: key_value,
        default,
    } = GetenvCallArgs::from_args(args, vm)?;
    if let Some(key) = key_value.as_str(vm) {
        let key = key.to_owned();
        key_value.drop_with(vm.heap);
        Ok(CallResult::OsCall(OsFunctionCall::Getenv(GetenvArgs {
            key,
            default: MontyObject::export(default, vm)?,
        })))
    } else {
        let type_name = key_value.py_type_name_heap(vm.heap, vm.interns);
        key_value.drop_with(vm.heap);

        default.drop_with(vm.heap);
        Err(ExcType::type_error(format!("str expected, not {type_name}")))
    }
}

/// `os.listdir(path=None)` argument shape — clinic-parsed with the
/// `at_most_total` pre-count (`listdir() takes at most 1 argument (2 given)`).
#[derive(FromArgs)]
#[from_args(name = "listdir", at_most_total)]
struct ListdirArgs {
    #[from_args(default = Value::None)]
    path: Value,
}

/// Implementation of `os.listdir(path=None)`.
///
/// Reuses the `Iterdir` OS call (host returns full child paths) with a
/// [`PreConversionEffect::ListdirNames`] — armed at dispatch, not here — so the
/// resume reduces them to bare entry names. `None` maps to `'.'` like
/// CPython, which the VM resolves to the working directory on its way out.
fn listdir(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ListdirArgs { path } = ListdirArgs::from_args(args, vm)?;
    defer_drop!(path, vm);
    let path = if matches!(path, Value::None) {
        MontyPath::from(".")
    } else {
        extract_os_path(path, "listdir", "path", PathAccepts::FdOrNone, vm)?
    };
    Ok(CallResult::OsCallWithEffect {
        call: OsFunctionCall::Iterdir(path),
        effect: PreConversionEffect::ListdirNames.into(),
    })
}

/// `os.stat(path, *, dir_fd=None, follow_symlinks=True)` argument shape.
/// `follow_symlinks` uses [`LaxBool`] — CPython truth-tests it, so any value
/// is accepted.
#[derive(FromArgs)]
#[from_args(name = "stat", style = c_named)]
struct StatArgs {
    path: Value,
    #[from_args(kw_only, default = Value::None)]
    dir_fd: Value,
    #[from_args(kw_only, default = LaxBool::new(true))]
    follow_symlinks: LaxBool,
}

/// Implementation of `os.stat(path)` — yields the same `Stat` OS call as
/// `Path.stat()`. `follow_symlinks=False` (lstat) is not supported.
fn stat(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let StatArgs {
        path,
        dir_fd,
        follow_symlinks,
    } = StatArgs::from_args(args, vm)?;
    defer_drop!(path, vm);
    defer_drop!(dir_fd, vm);
    let path = extract_os_path(path, "stat", "path", PathAccepts::Fd, vm)?;
    check_dir_fd(dir_fd, vm)?;
    if follow_symlinks.bool() {
        Ok(CallResult::OsCall(OsFunctionCall::Stat(path)))
    } else {
        Err(ExcType::not_implemented_os_arg(Some("stat"), "follow_symlinks"))
    }
}

/// `os.mkdir(path, mode=0o777, *, dir_fd=None)` argument shape.
#[derive(FromArgs)]
#[from_args(name = "mkdir", style = c_named)]
struct MkdirArgs {
    path: Value,
    #[from_args(default = Value::Int(0o777))]
    mode: Value,
    #[from_args(kw_only, default = Value::None)]
    dir_fd: Value,
}

/// Implementation of `os.mkdir(path, mode=0o777)` — single level, no
/// exist-tolerance. `mode` is validated but ignored: Monty's filesystem
/// backends do not model POSIX permission bits.
fn mkdir(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let MkdirArgs { path, mode, dir_fd } = MkdirArgs::from_args(args, vm)?;
    defer_drop!(path, vm);
    defer_drop!(mode, vm);
    defer_drop!(dir_fd, vm);
    let path = extract_os_path(path, "mkdir", "path", PathAccepts::NoFd, vm)?;
    check_mode(mode, vm)?;
    check_dir_fd(dir_fd, vm)?;
    Ok(CallResult::OsCall(OsFunctionCall::Mkdir(MkdirCallArgs {
        path,
        parents: false,
        exist_ok: false,
    })))
}

/// `os.makedirs(name, mode=0o777, exist_ok=False)` argument shape — a pure
/// Python `def` in CPython, hence `style = def`. `exist_ok` uses [`LaxBool`]
/// (truth-tested, never type-checked) like the sibling `PathMkdirArgs`.
#[derive(FromArgs)]
#[from_args(name = "makedirs", style = def)]
struct MakedirsArgs {
    name: Value,
    #[from_args(default = Value::Int(0o777))]
    mode: Value,
    #[from_args(default = LaxBool::new(false))]
    exist_ok: LaxBool,
}

/// Implementation of `os.makedirs(name, mode=0o777, exist_ok=False)` —
/// recursive `mkdir` via the `parents=True` flag on the `Mkdir` OS call.
fn makedirs(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let MakedirsArgs { name, mode, exist_ok } = MakedirsArgs::from_args(args, vm)?;
    defer_drop!(name, vm);
    defer_drop!(mode, vm);
    // CPython's `makedirs` body starts with `path.split(name)`, whose
    // `fspath` call produces this wording (not the `mkdir` converter's).
    let path = extract_path(name, vm, ExcType::type_error_fspath)?;
    check_mode(mode, vm)?;
    Ok(CallResult::OsCall(OsFunctionCall::Mkdir(MkdirCallArgs {
        path,
        parents: true,
        exist_ok: exist_ok.bool(),
    })))
}

/// `os.remove(path, *, dir_fd=None)` argument shape.
#[derive(FromArgs)]
#[from_args(name = "remove", style = c_named)]
struct RemoveArgs {
    path: Value,
    #[from_args(kw_only, default = Value::None)]
    dir_fd: Value,
}

/// Implementation of `os.remove(path)` — yields the same `Unlink` OS call as
/// `Path.unlink()`.
fn remove(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let RemoveArgs { path, dir_fd } = RemoveArgs::from_args(args, vm)?;
    single_path_call(path, dir_fd, "remove", OsFunctionCall::Unlink, vm)
}

/// `os.unlink(path, *, dir_fd=None)` argument shape.
#[derive(FromArgs)]
#[from_args(name = "unlink", style = c_named)]
struct UnlinkArgs {
    path: Value,
    #[from_args(kw_only, default = Value::None)]
    dir_fd: Value,
}

/// Implementation of `os.unlink(path)` — alias of [`remove`] with its own
/// name in error messages.
fn unlink(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let UnlinkArgs { path, dir_fd } = UnlinkArgs::from_args(args, vm)?;
    single_path_call(path, dir_fd, "unlink", OsFunctionCall::Unlink, vm)
}

/// Shared body of [`remove`] / [`unlink`] / [`rmdir`]: validate the path and
/// `dir_fd`, then build the OS call via `make_call`.
fn single_path_call(
    path: Value,
    dir_fd: Value,
    func: &'static str,
    make_call: impl FnOnce(MontyPath) -> OsFunctionCall,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    defer_drop!(path, vm);
    defer_drop!(dir_fd, vm);
    let path = extract_os_path(path, func, "path", PathAccepts::NoFd, vm)?;
    check_dir_fd(dir_fd, vm)?;
    Ok(CallResult::OsCall(make_call(path)))
}

/// `os.rmdir(path, *, dir_fd=None)` argument shape.
#[derive(FromArgs)]
#[from_args(name = "rmdir", style = c_named)]
struct RmdirArgs {
    path: Value,
    #[from_args(kw_only, default = Value::None)]
    dir_fd: Value,
}

/// Implementation of `os.rmdir(path)` — yields the same `Rmdir` OS call as
/// `Path.rmdir()`.
fn rmdir(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let RmdirArgs { path, dir_fd } = RmdirArgs::from_args(args, vm)?;
    single_path_call(path, dir_fd, "rmdir", OsFunctionCall::Rmdir, vm)
}

/// `os.rename(src, dst, *, src_dir_fd=None, dst_dir_fd=None)` argument shape.
#[derive(FromArgs)]
#[from_args(name = "rename", style = c_named)]
struct RenameArgs {
    src: Value,
    dst: Value,
    #[from_args(kw_only, default = Value::None)]
    src_dir_fd: Value,
    #[from_args(kw_only, default = Value::None)]
    dst_dir_fd: Value,
}

/// Implementation of `os.rename(src, dst)`.
fn rename(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let RenameArgs {
        src,
        dst,
        src_dir_fd,
        dst_dir_fd,
    } = RenameArgs::from_args(args, vm)?;
    rename_like(src, dst, src_dir_fd, dst_dir_fd, false, vm)
}

/// `os.replace(src, dst, *, src_dir_fd=None, dst_dir_fd=None)` argument shape.
#[derive(FromArgs)]
#[from_args(name = "replace", style = c_named)]
struct ReplaceArgs {
    src: Value,
    dst: Value,
    #[from_args(kw_only, default = Value::None)]
    src_dir_fd: Value,
    #[from_args(kw_only, default = Value::None)]
    dst_dir_fd: Value,
}

/// Implementation of `os.replace(src, dst)` — same `Rename` OS call as
/// [`rename`]; overwrite behavior is whatever the host backend does.
fn replace(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ReplaceArgs {
        src,
        dst,
        src_dir_fd,
        dst_dir_fd,
    } = ReplaceArgs::from_args(args, vm)?;
    rename_like(src, dst, src_dir_fd, dst_dir_fd, true, vm)
}

/// Shared body of [`rename`] / [`replace`]: validate both endpoints and the
/// fd keywords (type errors per-fd first, then the combined
/// `NotImplementedError`, matching CPython's `internal_rename` ordering).
fn rename_like(
    src: Value,
    dst: Value,
    src_dir_fd: Value,
    dst_dir_fd: Value,
    replace: bool,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    let func = if replace { "replace" } else { "rename" };
    defer_drop!(src, vm);
    defer_drop!(dst, vm);
    defer_drop!(src_dir_fd, vm);
    defer_drop!(dst_dir_fd, vm);
    let src = extract_os_path(src, func, "src", PathAccepts::NoFd, vm)?;
    let dst = extract_os_path(dst, func, "dst", PathAccepts::NoFd, vm)?;
    // Non-short-circuiting `|`: both fds are type-checked before either is
    // rejected as unsupported, matching CPython's converter ordering.
    if dir_fd_specified(src_dir_fd, vm)? | dir_fd_specified(dst_dir_fd, vm)? {
        Err(ExcType::not_implemented_os_arg(Some(func), "src_dir_fd and dst_dir_fd"))
    } else {
        Ok(CallResult::OsCall(OsFunctionCall::Rename(RenameCallArgs { src, dst })))
    }
}

/// `os.fspath(path)` argument shape — clinic-parsed with the `at_most_total`
/// pre-count (`fspath() takes at most 1 argument (2 given)`).
#[derive(FromArgs)]
#[from_args(name = "fspath", style = c_named, at_most_total)]
struct FspathArgs {
    path: Value,
}

/// Implementation of `os.fspath(path)` — pure, no host involvement: `str` and
/// `bytes` pass through unchanged, `Path` and `DirEntry` yield their string form.
fn fspath(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let FspathArgs { path } = FspathArgs::from_args(args, vm)?;
    match path.py_type_heap(vm.heap).native() {
        Some(Type::Str | Type::Bytes) => Ok(CallResult::Value(path)),
        Some(Type::Path | Type::DirEntry) => {
            let text = value_to_owned_string(&path, vm.heap, vm.interns).expect("a path-like always yields a string");
            path.drop_with(vm.heap);
            Ok(CallResult::Value(Value::from_str(text, vm.heap)))
        }
        _ => {
            let type_name = path.py_type_name_heap(vm.heap, vm.interns).into_owned();
            path.drop_with(vm.heap);
            Err(ExcType::type_error_fspath(&type_name))
        }
    }
}

/// `str`/`Path` → [`MontyPath`] for an `os` function's path argument,
/// raising the `path_t` converter's errors with `func`/`arg` naming the
/// callsite (see [`PathArgError`]).
pub(super) fn extract_os_path(
    value: &Value,
    func: &'static str,
    arg: &'static str,
    accepts: PathAccepts,
    vm: &VM<'_>,
) -> RunResult<MontyPath> {
    extract_accepted_path(value, accepts, vm).map_err(|err| err.into_error(func, arg))
}

/// [`extract_os_path`] with the failure kept as data, for the predicates
/// (a closed fd answers `False`) and `samefile` (the second path's error is
/// raised only after the first stat, as CPython orders them).
pub(super) fn extract_accepted_path(
    value: &Value,
    accepts: PathAccepts,
    vm: &VM<'_>,
) -> Result<MontyPath, PathArgError> {
    match fd_argument(value, vm) {
        // `listdir` reaches its fd through `fdopendir`, whose error names no file
        Some(PathArgError::BadFd { .. }) if matches!(accepts, PathAccepts::FdOrNone) => {
            Err(PathArgError::BadFd { fd: None })
        }
        Some(err) if accepts.allows_fd() => Err(err),
        _ => value_to_owned_string(value, vm.heap, vm.interns)
            .map(MontyPath::new)
            .ok_or_else(|| PathArgError::Type {
                accepted: accepts.phrase_for(value, vm).to_owned(),
                type_name: value.py_type_name_heap(vm.heap, vm.interns).into_owned(),
            }),
    }
}

/// Why a path argument was refused, as plain data so `samefile` can store
/// the second path's error until the first stat has succeeded.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum PathArgError {
    /// The `path_t` converter's TypeError: its accepted-types phrase and the
    /// rejected type's name.
    Type { accepted: String, type_name: String },
    /// An fd, which is always closed in the sandbox: `EBADF`, naming the fd
    /// as the argument spelled it unless the call reports none.
    BadFd { fd: Option<String> },
    /// An int outside C `int`: `_fd_converter`'s OverflowError.
    FdOverflow { above: bool },
}

impl PathArgError {
    /// The exception, with `func`/`arg` naming the callsite in the TypeError.
    pub(crate) fn into_error(self, func: &str, arg: &str) -> RunError {
        match self {
            Self::Type { accepted, type_name } => ExcType::type_error_os_path(func, arg, &accepted, &type_name),
            Self::BadFd { fd } => ExcType::bad_file_descriptor(fd.as_deref()),
            Self::FdOverflow { above } => fd_overflow_error(above),
        }
    }
}

/// CPython's `_fd_converter` applied to an int or bool (which it fd-converts
/// with only a `RuntimeWarning`): a C-int value is a closed fd, the rest
/// overflow. `None` for any other type.
fn fd_argument(value: &Value, vm: &VM<'_>) -> Option<PathArgError> {
    match value {
        Value::Bool(fd) => Some(PathArgError::BadFd {
            fd: Some(if *fd { "True" } else { "False" }.to_owned()),
        }),
        Value::Int(fd) => Some(match i32::try_from(*fd) {
            Ok(_) => PathArgError::BadFd {
                fd: Some(fd.to_string()),
            },
            Err(_) => PathArgError::FdOverflow { above: *fd > 0 },
        }),
        // Big ints (`LongInt`) are outside i64, so far outside C int.
        _ => value.as_long_int(vm).map(|n| PathArgError::FdOverflow {
            above: !n.is_negative(),
        }),
    }
}

/// `_fd_converter`'s OverflowError for an int outside C `int`.
fn fd_overflow_error(above: bool) -> RunError {
    if above {
        ExcType::overflow_fd_maximum()
    } else {
        ExcType::overflow_fd_minimum()
    }
}

/// Which `path_t` converter kinds an `os` function accepts in CPython.
///
/// Drives the accepted-types phrase in the converter TypeError. Monty takes
/// `str`/`Path`, and an int where an fd is allowed, so the phrase has two
/// forms: CPython's verbatim (so types CPython also rejects get a
/// byte-identical message) and one without `bytes`, used when the rejected
/// value is `bytes` — otherwise the error would list the very type it just
/// refused.
#[derive(Clone, Copy)]
pub(super) enum PathAccepts {
    /// `path_t(allow_fd=False)` — `mkdir`, `remove`, `unlink`, `rmdir`, `rename`.
    NoFd,
    /// `path_t(allow_fd=True)` — `stat`.
    Fd,
    /// `path_t(nullable=True, allow_fd=True)` — `listdir`.
    FdOrNone,
}

impl PathAccepts {
    /// Whether CPython's converter takes an int as an fd here.
    fn allows_fd(self) -> bool {
        matches!(self, Self::Fd | Self::FdOrNone)
    }

    /// The accepted-types phrase for a value this converter is rejecting.
    pub(super) fn phrase_for(self, value: &Value, vm: &VM<'_>) -> &'static str {
        // `bytes` paths are the one kind CPython takes and Monty never will;
        // everything else keeps CPython's wording exactly.
        let refused = value.py_type_heap(vm.heap) == Type::Bytes;
        match (self, refused) {
            (Self::NoFd, false) => "string, bytes or os.PathLike",
            (Self::Fd, false) => "string, bytes, os.PathLike or integer",
            (Self::FdOrNone, false) => "string, bytes, os.PathLike, integer or None",
            (Self::NoFd, true) => "string or os.PathLike",
            (Self::Fd, true) => "string, os.PathLike or integer",
            (Self::FdOrNone, true) => "string, os.PathLike, integer or None",
        }
    }
}

/// Core `str`/`Path` → [`MontyPath`] extraction; `type_error` supplies the
/// per-callsite wording (the `path_t` converter's or `os.fspath`'s).
fn extract_path(value: &Value, vm: &VM<'_>, type_error: impl FnOnce(&str) -> RunError) -> RunResult<MontyPath> {
    value_to_owned_string(value, vm.heap, vm.interns).map_or_else(
        || Err(type_error(&value.py_type_name_heap(vm.heap, vm.interns))),
        |path| Ok(MontyPath::new(path)),
    )
}

/// Validates a `dir_fd` keyword for the single-fd functions: `None` passes,
/// anything specified is rejected — ints with CPython's platform
/// `NotImplementedError`, other types with the converter TypeError.
fn check_dir_fd(value: &Value, vm: &VM<'_>) -> RunResult<()> {
    if dir_fd_specified(value, vm)? {
        Err(ExcType::not_implemented_os_arg(None, "dir_fd"))
    } else {
        Ok(())
    }
}

/// Type-checks a `dir_fd`-shaped value like CPython's `dir_fd_converter`
/// (`argument should be integer or None, not {type}`; out-of-C-int-range ints
/// raise the fd `OverflowError`), returning whether a (necessarily
/// unsupported) fd was actually supplied.
fn dir_fd_specified(value: &Value, vm: &VM<'_>) -> RunResult<bool> {
    match (value, fd_argument(value, vm)) {
        (Value::None, _) => Ok(false),
        (_, Some(PathArgError::FdOverflow { above })) => Err(fd_overflow_error(above)),
        (_, Some(_)) => Ok(true),
        (_, None) => Err(ExcType::type_error_dir_fd(
            &value.py_type_name_heap(vm.heap, vm.interns),
        )),
    }
}

/// Validates a `mode` argument as an int fitting C `int`, raising CPython's
/// `'{type}' object cannot be interpreted as an integer` / the C-int
/// `OverflowError`. The value itself is ignored — Monty does not model POSIX
/// permission bits.
pub(crate) fn check_mode(value: &Value, vm: &mut VM<'_>) -> RunResult<()> {
    match value {
        Value::Bool(_) => Ok(()),
        Value::Int(mode) => i32::try_from(*mode).map(|_| ()).map_err(|_| ExcType::overflow_c_int()),
        _ => match value.py_type_heap(vm.heap) {
            // Big ints (`LongInt`) are outside i64, so far outside C int.
            TypeRef::Native(Type::Int) => Err(ExcType::overflow_c_int()),
            other => {
                if let Some(index) = value.py_index_impl_sync(vm)? {
                    defer_drop!(index, vm);
                    check_mode(index, vm)
                } else {
                    Err(ExcType::type_error_not_integer(&other.name(vm.heap, vm.interns)))
                }
            }
        },
    }
}
