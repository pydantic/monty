//! Conversions between `monty.v1.OsCall` and [`OsFunctionCall`].
//! Payloads move between the wire and the call without cloning.
//! The value-typed argument `Getenv.default` indexes the message's arena.

use std::{collections::HashSet, time::Duration};

use monty_types::{
    CreateExclusiveCallArgs, GetenvArgs, ImportArgs, MAX_TIMEZONE_OFFSET_SECONDS, MIN_TIMEZONE_OFFSET_SECONDS,
    MkdirCallArgs, MontyPath, MontyTimeZone, MontyUuid, OpenCallArgs, OsFunctionCall, PathBytesDataArgs,
    PathStringDataArgs, RenameCallArgs, ScanArgs, SourceRange, TypeHintsTarget, UrandomArgs, WriteBytesAtArgs,
    sleep_duration, unstable,
};

use crate::{
    BudgetVec,
    convert::{ProtoConvertError, root_object},
    pb::{
        self, TimeZone, Unit,
        os_call::{self, Call, get_type_hints},
    },
    wire::{WireArena, uuid_to_pb},
};

/// Builds the `OsCall` envelope: call id, typed arm, the eager-await hint,
/// the call's source position and, for `Getenv`, the arena its default indexes.
#[must_use]
pub fn os_call_to_proto(
    call_id: u32,
    call: OsFunctionCall,
    allow_eager_await: bool,
    position: &SourceRange,
) -> pb::OsCall {
    let (call, values) = call_to_proto(call);
    pb::OsCall {
        call_id,
        values,
        call: Some(call),
        allow_eager_await,
        position: Some(position.into()),
    }
}

/// Validates a decoded OS call envelope into its call id and typed call.
pub fn os_call_from_proto(call: pb::OsCall) -> Result<(u32, OsFunctionCall), ProtoConvertError> {
    let kind = call.call.ok_or(ProtoConvertError::MissingField("OsCall.call"))?;
    let function_call = match kind {
        os_call::Call::Getenv(g) => OsFunctionCall::Getenv(GetenvArgs {
            key: g.key,
            default: root_object(call.values, g.default, "OsCall.values")?,
        }),
        other => other.try_into()?,
    };
    Ok((call.call_id, function_call))
}

/// The typed wire arm of a call, with the arena `Getenv.default` indexes
/// (`None` for the value-free arms). Private so no caller can send a
/// `Getenv` without its arena.
fn call_to_proto(call: OsFunctionCall) -> (os_call::Call, Option<WireArena>) {
    let mut values = None;
    let call = match call {
        OsFunctionCall::Exists(p) => Call::Exists(p.into_string()),
        OsFunctionCall::IsFile(p) => Call::IsFile(p.into_string()),
        OsFunctionCall::IsDir(p) => Call::IsDir(p.into_string()),
        OsFunctionCall::IsSymlink(p) => Call::IsSymlink(p.into_string()),
        OsFunctionCall::ReadText(p) => Call::ReadText(p.into_string()),
        OsFunctionCall::ReadBytes(p) => Call::ReadBytes(p.into_string()),
        OsFunctionCall::Stat(p) => Call::Stat(p.into_string()),
        OsFunctionCall::Iterdir(p) => Call::Iterdir(p.into_string()),
        OsFunctionCall::Resolve(p) => Call::Resolve(p.into_string()),
        OsFunctionCall::Absolute(p) => Call::Absolute(p.into_string()),
        OsFunctionCall::Unlink(p) => Call::Unlink(p.into_string()),
        OsFunctionCall::Rmdir(p) => Call::Rmdir(p.into_string()),
        OsFunctionCall::WriteText(a) => Call::WriteText(text_write(a)),
        OsFunctionCall::AppendText(a) => Call::AppendText(text_write(a)),
        OsFunctionCall::WriteBytes(a) => Call::WriteBytes(bytes_write(a)),
        OsFunctionCall::AppendBytes(a) => Call::AppendBytes(bytes_write(a)),
        OsFunctionCall::WriteBytesAt(a) => Call::WriteBytesAt(os_call::WriteBytesAt {
            path: a.path.into_string(),
            offset: a.offset,
            data: a.data.into(),
        }),
        OsFunctionCall::Open(a) => Call::Open(os_call::Open {
            path: a.path.into_string(),
            mode: a.mode.as_str().to_owned(),
        }),
        OsFunctionCall::CreateExclusive(a) => Call::CreateExclusive(os_call::CreateExclusive {
            path: a.path.into_string(),
            mode: a.mode.as_str().to_owned(),
            permissions: a.permissions,
        }),
        OsFunctionCall::Mkdir(a) => Call::Mkdir(os_call::Mkdir {
            path: a.path.into_string(),
            parents: a.parents,
            exist_ok: a.exist_ok,
        }),
        OsFunctionCall::Rename(a) => Call::Rename(os_call::Rename {
            src: a.src.into_string(),
            dst: a.dst.into_string(),
        }),
        OsFunctionCall::Getenv(a) => {
            let (graph, root) = unstable::into_graph_parts(a.default);
            values = Some(WireArena::new(graph));
            Call::Getenv(os_call::Getenv {
                key: a.key,
                default: root.0,
            })
        }
        OsFunctionCall::GetEnviron => Call::GetEnviron(Unit {}),
        OsFunctionCall::DateToday => Call::DateToday(Unit {}),
        OsFunctionCall::DateTimeNow(tz) => Call::DateTimeNow(os_call::DateTimeNow {
            tz: tz.map(timezone_to_proto),
        }),
        OsFunctionCall::Urandom(a) => Call::Urandom(os_call::Urandom { size: a.size }),
        OsFunctionCall::Time(caller) => Call::Time(os_call::TimeCall {
            caller: caller.as_str().to_owned(),
        }),
        OsFunctionCall::Sleep(delay) => Call::Sleep(os_call::Sleep {
            seconds: delay.as_secs_f64(),
        }),
        OsFunctionCall::AsyncSleep(delay) => Call::AsyncSleep(os_call::AsyncSleep {
            delay: delay.as_secs_f64(),
        }),
        OsFunctionCall::SystemSleep(delay) => Call::SystemSleep(os_call::Sleep {
            seconds: delay.as_secs_f64(),
        }),
        OsFunctionCall::AsyncSystemSleep(delay) => Call::AsyncSystemSleep(os_call::AsyncSleep {
            delay: delay.as_secs_f64(),
        }),
        OsFunctionCall::Import(a) => Call::Import(os_call::Import {
            module: a.module,
            search_path: a.search_path.into(),
        }),
        OsFunctionCall::ImportStubs(modules) => Call::ImportStubs(os_call::ImportStubs {
            modules: modules.into(),
            file: None,
        }),
        OsFunctionCall::ImportTypeFile(a) => Call::ImportStubs(os_call::ImportStubs {
            modules: BudgetVec::default(),
            file: Some(os_call::Import {
                module: a.module,
                search_path: a.search_path.into(),
            }),
        }),
        OsFunctionCall::GetTypeHints(target) => Call::GetTypeHints(os_call::GetTypeHints {
            target: Some(match target {
                TypeHintsTarget::Function(name) => get_type_hints::Target::Function(name),
                TypeHintsTarget::Class(id) => get_type_hints::Target::ClassId(uuid_to_pb(&id)),
            }),
        }),
        OsFunctionCall::Scan(a) => Call::Scan(os_call::Scan {
            path: a.path.into_string(),
            max_depth: a.max_depth,
            follow_symlinks: a.follow_symlinks,
            pattern: a.pattern.unwrap_or_default().into(),
            case_sensitive: a.case_sensitive,
            recurse_symlinks: a.recurse_symlinks,
        }),
    };
    (call, values)
}

/// The value-free arms; `Getenv` needs the envelope's arena, see
/// [`os_call_from_proto`].
impl TryFrom<os_call::Call> for OsFunctionCall {
    type Error = ProtoConvertError;

    fn try_from(call: os_call::Call) -> Result<Self, ProtoConvertError> {
        Ok(match call {
            os_call::Call::Exists(p) => Self::Exists(MontyPath::new(p)),
            os_call::Call::IsFile(p) => Self::IsFile(MontyPath::new(p)),
            os_call::Call::IsDir(p) => Self::IsDir(MontyPath::new(p)),
            os_call::Call::IsSymlink(p) => Self::IsSymlink(MontyPath::new(p)),
            os_call::Call::ReadText(p) => Self::ReadText(MontyPath::new(p)),
            os_call::Call::ReadBytes(p) => Self::ReadBytes(MontyPath::new(p)),
            os_call::Call::Stat(p) => Self::Stat(MontyPath::new(p)),
            os_call::Call::Iterdir(p) => Self::Iterdir(MontyPath::new(p)),
            os_call::Call::Resolve(p) => Self::Resolve(MontyPath::new(p)),
            os_call::Call::Absolute(p) => Self::Absolute(MontyPath::new(p)),
            os_call::Call::Unlink(p) => Self::Unlink(MontyPath::new(p)),
            os_call::Call::Rmdir(p) => Self::Rmdir(MontyPath::new(p)),
            os_call::Call::WriteText(a) => Self::WriteText(text_args(a)),
            os_call::Call::AppendText(a) => Self::AppendText(text_args(a)),
            os_call::Call::WriteBytes(a) => Self::WriteBytes(bytes_args(a)),
            os_call::Call::AppendBytes(a) => Self::AppendBytes(bytes_args(a)),
            os_call::Call::WriteBytesAt(a) => {
                let args = WriteBytesAtArgs {
                    path: MontyPath::new(a.path),
                    offset: a.offset,
                    data: a.data.into(),
                };
                args.validate().map_err(|reason| ProtoConvertError::InvalidValue {
                    field: "WriteBytesAt.offset",
                    reason: reason.to_owned(),
                })?;
                Self::WriteBytesAt(args)
            }
            os_call::Call::Open(o) => Self::Open(OpenCallArgs {
                mode: o.mode.parse().map_err(|_| ProtoConvertError::InvalidFileMode(o.mode))?,
                path: MontyPath::new(o.path),
            }),
            os_call::Call::CreateExclusive(c) => {
                let args = CreateExclusiveCallArgs {
                    path: MontyPath::new(c.path),
                    mode: c.mode.parse().map_err(|_| ProtoConvertError::InvalidFileMode(c.mode))?,
                    permissions: c.permissions,
                };
                args.validate().map_err(|reason| ProtoConvertError::InvalidValue {
                    field: "CreateExclusive.permissions",
                    reason: reason.to_owned(),
                })?;
                Self::CreateExclusive(args)
            }
            os_call::Call::Mkdir(m) => Self::Mkdir(MkdirCallArgs {
                path: MontyPath::new(m.path),
                parents: m.parents,
                exist_ok: m.exist_ok,
            }),
            os_call::Call::Rename(r) => Self::Rename(RenameCallArgs {
                src: MontyPath::new(r.src),
                dst: MontyPath::new(r.dst),
            }),
            os_call::Call::Getenv(_) => {
                return Err(ProtoConvertError::InvalidValue {
                    field: "OsCall.getenv",
                    reason: "getenv carries a value and must be converted with its arena".to_owned(),
                });
            }
            os_call::Call::GetEnviron(_) => Self::GetEnviron,
            os_call::Call::DateToday(_) => Self::DateToday,
            // typed arm: the wire cannot express anything but an optional
            // timezone here, mirroring the VM's validation of `datetime.now`
            os_call::Call::DateTimeNow(now) => Self::DateTimeNow(now.tz.map(timezone_from_proto).transpose()?),
            os_call::Call::Urandom(u) => Self::Urandom(UrandomArgs { size: u.size }),
            os_call::Call::Time(t) => Self::Time(
                t.caller
                    .parse()
                    .map_err(|_| ProtoConvertError::InvalidTimeCaller(t.caller))?,
            ),
            os_call::Call::Sleep(s) => Self::Sleep(field_sleep_duration(s.seconds, "Sleep.seconds")?),
            os_call::Call::AsyncSleep(s) => Self::AsyncSleep(field_sleep_duration(s.delay, "AsyncSleep.delay")?),
            os_call::Call::SystemSleep(s) => Self::SystemSleep(field_sleep_duration(s.seconds, "Sleep.seconds")?),
            os_call::Call::AsyncSystemSleep(s) => {
                Self::AsyncSystemSleep(field_sleep_duration(s.delay, "AsyncSleep.delay")?)
            }
            os_call::Call::Import(i) => Self::Import(ImportArgs {
                module: i.module,
                search_path: i.search_path.into_iter().collect(),
            }),
            os_call::Call::ImportStubs(i) => {
                if let Some(file) = i.file {
                    if !i.modules.is_empty() || file.search_path.is_empty() {
                        return Err(ProtoConvertError::InvalidValue {
                            field: "ImportStubs.file",
                            reason: "file lookup requires a search path and no host module names".to_owned(),
                        });
                    }
                    return Ok(Self::ImportTypeFile(ImportArgs {
                        module: file.module,
                        search_path: file.search_path.into_iter().collect(),
                    }));
                }
                // the worker asks about each module once; a repeat would multiply the host's factory work
                let modules: Vec<String> = i.modules.into_iter().collect();
                let mut seen = HashSet::with_capacity(modules.len());
                if let Some(repeated) = modules.iter().find(|m| !seen.insert(m.as_str())) {
                    return Err(ProtoConvertError::InvalidValue {
                        field: "ImportStubs.modules",
                        reason: format!("module {repeated:?} is asked about twice"),
                    });
                }
                Self::ImportStubs(modules)
            }
            os_call::Call::GetTypeHints(hints) => Self::GetTypeHints(
                match hints
                    .target
                    .ok_or(ProtoConvertError::MissingField("GetTypeHints.target"))?
                {
                    get_type_hints::Target::Function(name) => TypeHintsTarget::Function(name),
                    get_type_hints::Target::ClassId(id) => {
                        TypeHintsTarget::Class(MontyUuid::try_from_slice(&id.data).ok_or_else(|| {
                            ProtoConvertError::InvalidValue {
                                field: "GetTypeHints.class_id",
                                reason: format!("uuid must be 16 bytes, got {}", id.data.len()),
                            }
                        })?)
                    }
                },
            ),
            // An empty pattern reads as a plain listing. The interpreter sends `listing(Some(0))`
            // for a fully literal glob, and `glob` with no parts derives `max_depth: Some(0)` too,
            // so either way the host lists the root alone.
            os_call::Call::Scan(scan) => Self::Scan(ScanArgs {
                path: MontyPath::new(scan.path),
                max_depth: scan.max_depth,
                follow_symlinks: scan.follow_symlinks,
                pattern: (!scan.pattern.is_empty()).then(|| scan.pattern.into_inner()),
                case_sensitive: scan.case_sensitive,
                recurse_symlinks: scan.recurse_symlinks,
            }),
        })
    }
}

fn timezone_to_proto(tz: MontyTimeZone) -> TimeZone {
    TimeZone {
        offset_seconds: tz.offset_seconds,
        name: tz.name,
    }
}

/// Validates a worker-supplied fixed offset into the range `datetime.timezone`
/// accepts, so a compromised worker cannot hand the host an impossible zone.
fn timezone_from_proto(tz: TimeZone) -> Result<MontyTimeZone, ProtoConvertError> {
    if !(MIN_TIMEZONE_OFFSET_SECONDS..=MAX_TIMEZONE_OFFSET_SECONDS).contains(&tz.offset_seconds) {
        return Err(ProtoConvertError::InvalidValue {
            field: "TimeZone.offset_seconds",
            reason: format!(
                "{} is outside the range {MIN_TIMEZONE_OFFSET_SECONDS}..={MAX_TIMEZONE_OFFSET_SECONDS}",
                tz.offset_seconds
            ),
        });
    }
    Ok(MontyTimeZone {
        offset_seconds: tz.offset_seconds,
        name: tz.name,
    })
}

/// Validates wire seconds into a `Duration`.
///
/// A worker may be compromised, so a NaN, negative or unrepresentable delay is
/// refused here rather than reaching a host that would convert it — and panic
/// doing so.
fn field_sleep_duration(seconds: f64, field: &'static str) -> Result<Duration, ProtoConvertError> {
    sleep_duration(seconds).map_err(|_| ProtoConvertError::InvalidValue {
        field,
        reason: format!("sleep length {seconds} is not a finite, non-negative number of seconds"),
    })
}

/// `PathStringDataArgs` → wire `TextWrite`, moving the text payload.
fn text_write(args: PathStringDataArgs) -> os_call::TextWrite {
    os_call::TextWrite {
        path: args.path.into_string(),
        data: args.data,
    }
}

/// `PathBytesDataArgs` → wire `BytesWrite`, moving the bytes payload.
fn bytes_write(args: PathBytesDataArgs) -> os_call::BytesWrite {
    os_call::BytesWrite {
        path: args.path.into_string(),
        data: args.data.into(),
    }
}

/// Wire `TextWrite` → `PathStringDataArgs`, moving the text payload.
fn text_args(wire: os_call::TextWrite) -> PathStringDataArgs {
    PathStringDataArgs {
        path: MontyPath::new(wire.path),
        data: wire.data,
    }
}

/// Wire `BytesWrite` → `PathBytesDataArgs`, moving the bytes payload.
fn bytes_args(wire: os_call::BytesWrite) -> PathBytesDataArgs {
    PathBytesDataArgs {
        path: MontyPath::new(wire.path),
        data: wire.data.into_inner(),
    }
}
