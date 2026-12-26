//! Idle REPL dumps store execution state with the session metadata. Suspended
//! dumps store it in `vm_state` alongside the suspended stack and frames.

use std::sync::Arc;

use ahash::AHashMap;
use monty_types::SourceRange;
use serde::{Deserialize, Serialize, Serializer, de::IgnoredAny, ser::SerializeStruct};

use super::{CompileOptions, Executor, Interns, MontyRepl, NameMap, OsPolicy, ReplResolveFutures, ReplSnapshot};
use crate::{
    bytecode::{ExecutionState, LazyImports, ModuleCache, SnapshotDumpRef, SuspendedExecution},
    dump_format::DUMP_INTERNS,
    heap::TrackedHeap,
    types::SessionRandom,
    value::Value,
};

/// The idle session or the session metadata of a suspended snippet.
#[derive(Deserialize)]
#[serde(rename = "MontyRepl")]
pub(super) struct DumpedRepl<C = Arc<str>, R = SessionRandom, M = ModuleCache, L = LazyImports, G = Vec<Value>> {
    script_name: Arc<str>,
    next_input_id: u64,
    global_names: NameMap,
    interns: Interns,
    sources: AHashMap<String, Arc<str>>,
    options: CompileOptions,
    os_policy: Arc<OsPolicy>,
    #[serde(default)]
    legacy_binary_writes: bool,
    cwd: C,
    random: R,
    #[serde(default)]
    modules: M,
    #[serde(default)]
    lazy_imports: L,
    #[serde(default)]
    future_annotations: bool,
    #[serde(deserialize_with = "crate::dump_upgrade::names::deserialize_heap")]
    heap: TrackedHeap,
    globals: G,
}

/// Older suspended dumps include placeholders here; do not decode them as owners.
type Placeholder = Option<IgnoredAny>;
pub(super) type DumpedReplMetadata = DumpedRepl<Placeholder, Placeholder, Placeholder, Placeholder, Placeholder>;

impl<C, R, M, L, G> DumpedRepl<C, R, M, L, G> {
    fn into_repl(self, execution_state: impl FnOnce(C, R, M, L, G) -> ExecutionState) -> MontyRepl {
        MontyRepl {
            script_name: self.script_name,
            next_input_id: self.next_input_id,
            global_names: self.global_names,
            interns: self.interns,
            sources: self.sources,
            options: self.options,
            os_policy: self.os_policy,
            legacy_binary_writes: self.legacy_binary_writes,
            future_annotations: self.future_annotations,
            heap: self.heap,
            state: execution_state(self.cwd, self.random, self.modules, self.lazy_imports, self.globals),
        }
    }
}

impl From<DumpedRepl> for MontyRepl {
    fn from(dump: DumpedRepl) -> Self {
        dump.into_repl(|cwd, random, modules, lazy_imports, globals| ExecutionState {
            globals,
            cwd,
            random,
            modules,
            lazy_imports,
        })
    }
}

impl Serialize for MontyRepl {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ReplDumpRef {
            repl: self,
            interns: &self.interns,
            state: Some(&self.state),
        }
        .serialize(serializer)
    }
}

/// Omits execution state when the accompanying `vm_state` already contains it.
struct ReplDumpRef<'a> {
    repl: &'a MontyRepl,
    /// A suspended snippet has moved the active interns into its executor.
    interns: &'a Interns,
    state: Option<&'a ExecutionState>,
}

impl Serialize for ReplDumpRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let repl = self.repl;
        let fields = if self.state.is_some() { 15 } else { 10 };
        let mut map = serializer.serialize_struct("MontyRepl", fields)?;
        map.serialize_field("script_name", &repl.script_name)?;
        map.serialize_field("next_input_id", &repl.next_input_id)?;
        map.serialize_field("global_names", &repl.global_names)?;
        map.serialize_field("interns", &repl.interns)?;
        map.serialize_field("sources", &repl.sources)?;
        map.serialize_field("options", &repl.options)?;
        map.serialize_field("os_policy", &repl.os_policy)?;
        map.serialize_field("legacy_binary_writes", &repl.legacy_binary_writes)?;
        if let Some(state) = self.state {
            map.serialize_field("cwd", &state.cwd)?;
            map.serialize_field("random", &state.random)?;
            map.serialize_field("modules", &state.modules)?;
            map.serialize_field("lazy_imports", &state.lazy_imports)?;
        }
        map.serialize_field("future_annotations", &repl.future_annotations)?;
        DUMP_INTERNS.set(self.interns, || map.serialize_field("heap", &repl.heap))?;
        if let Some(state) = self.state {
            map.serialize_field("globals", &state.globals)?;
        }
        map.end()
    }
}

/// A REPL suspended on one host call or name lookup.
#[derive(Deserialize, Serialize)]
#[serde(rename = "ReplSnapshot")]
pub(super) struct DumpedReplSnapshot<R, E, V> {
    repl: R,
    executor: E,
    vm_state: V,
}

impl ReplSnapshot {
    /// Borrows the fields shared by both suspended REPL dump forms.
    fn dump_ref(&self) -> DumpedReplSnapshot<ReplDumpRef<'_>, &Executor, SnapshotDumpRef<'_>> {
        DumpedReplSnapshot {
            repl: ReplDumpRef {
                repl: &self.repl,
                interns: &self.executor.tables.interns,
                state: None,
            },
            executor: &self.executor,
            vm_state: SnapshotDumpRef::new(&self.repl.state, &self.vm_state),
        }
    }
}

impl Serialize for ReplSnapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.dump_ref().serialize(serializer)
    }
}

pub(super) type LoadReplSnapshot = DumpedReplSnapshot<DumpedReplMetadata, Executor, SuspendedExecution>;

impl From<LoadReplSnapshot> for ReplSnapshot {
    fn from(dump: LoadReplSnapshot) -> Self {
        restore_snapshot(dump.repl, dump.executor, dump.vm_state)
    }
}

/// Rejoins session metadata with execution state from the suspended VM record.
fn restore_snapshot(repl: DumpedReplMetadata, executor: Executor, vm_state: SuspendedExecution) -> ReplSnapshot {
    let SuspendedExecution { state, snapshot } = vm_state;
    ReplSnapshot {
        repl: repl.into_repl(|_, _, _, _, _| state),
        executor,
        vm_state: snapshot,
    }
}

/// A REPL suspended on unresolved futures.
#[derive(Deserialize, Serialize)]
#[serde(rename = "ReplResolveFutures")]
pub(super) struct DumpedReplFutures<R, E, V, C, P> {
    repl: R,
    executor: E,
    vm_state: V,
    pending_call_ids: C,
    position: P,
}

impl Serialize for ReplResolveFutures {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let DumpedReplSnapshot {
            repl,
            executor,
            vm_state,
        } = self.snapshot.dump_ref();
        DumpedReplFutures {
            repl,
            executor,
            vm_state,
            pending_call_ids: &self.pending_call_ids,
            position: &self.position,
        }
        .serialize(serializer)
    }
}

pub(super) type LoadReplFutures =
    DumpedReplFutures<DumpedReplMetadata, Executor, SuspendedExecution, Vec<u32>, SourceRange>;

impl From<LoadReplFutures> for ReplResolveFutures {
    fn from(dump: LoadReplFutures) -> Self {
        Self {
            snapshot: restore_snapshot(dump.repl, dump.executor, dump.vm_state),
            pending_call_ids: dump.pending_call_ids,
            position: dump.position,
        }
    }
}
